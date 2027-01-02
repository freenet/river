use crate::components::app::document_title::count_unread_behind_rooms_panel;
use crate::components::app::freenet_api::error_report::ErrorReport;
#[cfg(target_arch = "wasm32")]
use crate::components::app::notifications::request_permission_on_first_message;
use crate::components::app::receive_times::{
    first_seen_ms, format_delay, get_delay_secs_from, ReceiveTimes,
};
use crate::components::app::sync_info::{RoomSyncStatus, SYNC_INFO};
use crate::components::app::{
    MobileView, CURRENT_ROOM, EDIT_ROOM_MODAL, MEMBERS_PANEL_OPEN, MEMBER_INFO_MODAL, MOBILE_VIEW,
    NOTIFICATION_MODAL, ROOMS,
};
use crate::components::back_to_chat::CountBadge;
use crate::components::icons::*;
use crate::components::loading_dots::{SmallDots, WaveDots};
use crate::components::members::{
    deputy_badges_for_viewer, impersonation_checker_for_viewer, impersonation_warning_for_display,
    privilege_in_view, DeputyBadge,
};
#[cfg(test)]
use crate::components::scroll_to_latest::is_arrival;
#[cfg(target_arch = "wasm32")]
use crate::components::scroll_to_latest::observe_newest;
use crate::components::scroll_to_latest::LatestButton;
use crate::components::tooltip::WithTooltip;
use crate::room_data::{NotificationMode, SendMessageError};
use crate::util::confusable::{ImpersonationChecker, ImpersonationWarning};
use crate::util::display_name::display_nickname;
use crate::util::ecies::unseal_text_or_placeholder;
use crate::util::name_collision::{tagged, NameTags};
use crate::util::{
    date_separator_labels, format_utc_as_full_datetime, format_utc_as_local_time,
    get_current_system_time, local_message_date, local_today,
};
use owner_notice::OwnerNewcomerNotice;
pub(crate) mod avatar;
mod copy_selection;
mod emoji_picker;
mod failed_send_notice;
mod history_scroll;
mod history_window;
mod markdown;
mod mention;
mod mention_jump;
mod message_input;
mod newcomer_limit;
mod owner_notice;

/// How many dropped-message markers the newcomer note holds for `room` (a test hook reads it).
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub(crate) fn newcomer_marker_count(room: &ed25519_dalek::VerifyingKey) -> usize {
    newcomer_limit::marker_count(room)
}
mod not_member_notification;
mod notice_column;
mod outbox;
mod outbox_commit;
pub(crate) use self::outbox_commit::clear_room_now as clear_outbox_for_room_now;
#[cfg(target_arch = "wasm32")]
pub(crate) use self::outbox_commit::{
    has_signing as outbox_has_signing, has_unsent as outbox_has_unsent,
};
mod mobile_message_actions;
mod mobile_message_sheet;
mod mobile_sheet_drag;
mod mobile_surface;
pub(crate) mod newcomer_ban;
pub(crate) mod newcomer_sponsor;
pub(crate) use self::copy_selection::install_copy_selection_handler;
#[cfg(target_arch = "wasm32")]
pub(crate) use self::message_input::has_unsent_draft as composer_has_unsent_draft;
#[cfg(target_arch = "wasm32")]
pub(crate) use self::mobile_surface::any_open as mobile_surface_is_open;
pub(crate) use self::mobile_surface::narrow_for_render as narrow_window_for_render;
mod pending_effects;
mod reaction_focus;
mod reaction_order;
mod reaction_picker;
mod reply_highlight;
#[cfg(target_arch = "wasm32")]
pub(crate) use self::reaction_picker::is_open as reaction_picker_is_open;
pub(crate) use self::reply_highlight::{jump_to_newcomer_message, PENDING_MESSAGE_JUMP};
mod seal;
mod send_ahead;
use self::failed_send_notice::FailedSendNotice;
#[cfg(target_arch = "wasm32")]
use self::history_scroll::{
    complete_scroll_request, correct_view_after_patch, follow_arrival_at_end,
    install_scroll_settle_listener, land_at_end, note_newest_seen, note_patch_while_hidden,
    observe_history_resize, ROOM_HISTORY,
};
use self::history_scroll::{remember_reading_position, resolve_rendered_range, ReaderPosition};
use self::history_window::{grown_window, BACKFILL_LEAD_PX, INITIAL_WINDOW_ITEMS};
use self::markdown::{
    clean_reply_preview, description_to_html, member_names_fingerprint, prune_message_html_cache,
    render_message_html_and_snippet_cached, running_behind_freenet_gateway,
};
pub(crate) use self::markdown::{
    message_to_html, message_to_html_with_mentions, room_description_to_html,
};
use self::mobile_message_actions::{MobileActionsEntry, RowTarget};
use self::mobile_message_sheet::{MobileAction, MobileMessageSheet};
use self::mobile_surface::MobileSurfaceGuard;
use self::not_member_notification::NotMemberNotification;
use self::notice_column::NoticeColumn;
use self::outbox::{NewMessage, PendingEffect, PendingKind, OUTBOX};
use self::pending_effects::{apply_pending_effects, own_reaction_after_pending};
use self::reaction_picker::{ReactionInvoker, ReactionPicker, ReactionSurfaces};
use self::seal::SealInput;
use crate::components::conversation::message_input::MessageInput;
use crate::components::first_steps::{OfficialInviteLink, OwnRoomOrCode, StartButtons};
use crate::components::user_wait_dots::{RoomWaitDock, RoomWaitSpacer, WelcomeWaitSlot};
use chrono::{DateTime, Utc};
use dioxus::logger::tracing::*;
use dioxus::prelude::*;
use dioxus_free_icons::icons::fa_solid_icons::FaTriangleExclamation;
use dioxus_free_icons::Icon;
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfoV1};
use river_core::room_state::message::{
    AuthorizedMessageV1, MessageId, MessageV1, MessagesV1, RoomMessageBody,
};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;
use web_sys;

/// The `member_info` records of the owner and present members. Since
/// freenet/river#702 `member_info` can also hold records of members kept only
/// as ban evidence, who are not in the room: the @mention pickers and the name
/// lookup must not offer them.
fn present_member_infos(
    state: &river_core::room_state::ChatRoomStateV1,
) -> Vec<&AuthorizedMemberInfo> {
    let present = state.members.members_by_member_id();
    let owner_id = state.configuration.configuration.owner_member_id;
    state
        .member_info
        .member_info
        .iter()
        .filter(|info| {
            let id = info.member_info.member_id;
            id == owner_id || present.contains_key(&id)
        })
        .collect()
}

/// Snapshot the currently-open room's data, cloning it out of [`ROOMS`].
///
/// Called at INTERACTION time by the message-action handlers rather than
/// captured into them. A captured `RoomData` is a DEEP clone of the whole room
/// state — every retained message, member and signature — and Dioxus clones an
/// event-handler closure once per rendered row, so capturing made the
/// conversation's resident memory O(messages × state_size): measured at ~343 KB
/// per clone × 2 handlers × 1133 rows ≈ 0.8 GB in the "Off Topic" room, on top
/// of a WASM heap that never returns linear memory to the OS. Looking the room
/// up when the user actually clicks costs one clone per interaction instead of
/// two per row, and reads fresher state than a render-time snapshot would.
///
/// Keep this cheap to call and keep callers from capturing its result: the
/// per-row cost is the whole point. Pinned by
/// `message_action_handlers_do_not_capture_room_data`.
/// Look up `key` in `ROOMS` at interaction time without capturing `RoomData` in
/// per-row closures. Uses `try_read` to stay re-entrancy safe.
fn room_data_snapshot(key: ed25519_dalek::VerifyingKey) -> Option<crate::room_data::RoomData> {
    match ROOMS.try_read() {
        Ok(rooms) => rooms.map.get(&key).cloned(),
        Err(_) => {
            warn!("ROOMS signal busy while resolving room; action dropped");
            None
        }
    }
}

fn current_room_data_snapshot() -> Option<crate::room_data::RoomData> {
    // Scoped so the CURRENT_ROOM guard is dropped before ROOMS is read — the
    // same re-entrancy hazard the render-side lookup documents.
    let key = { CURRENT_ROOM.read().owner_key }?;
    // `try_read`, not `read`, for the reason the render-side lookup documents:
    // a Dioxus write guard's Drop notifies subscribers synchronously on Firefox
    // and can re-enter while ROOMS is still borrowed.
    //
    // A miss here means the action the reader just took is dropped, which the
    // old render-time capture could not do — so say so rather than failing
    // silently. It should not happen from a click handler (the event starts a
    // fresh task, with no ROOMS write guard on the stack); a warning in the
    // wild means that assumption is wrong somewhere.
    room_data_snapshot(key)
}

/// Who signs a message the user authors in a room: their verifying key, and
/// while this build still holds it, the private key as the signing fallback
/// (`signing::sign_message_with_fallback`).
struct ActionIdentity {
    author_vk: ed25519_dalek::VerifyingKey,
    fallback_key: Option<ed25519_dalek::SigningKey>,
}

impl ActionIdentity {
    fn of(room_data: &crate::room_data::RoomData) -> Option<Self> {
        Some(Self {
            author_vk: room_data.self_verifying_key()?,
            fallback_key: room_data.signing_key().cloned(),
        })
    }
}

/// The current room secret, for a private room; `None` for a public one.
/// `Some(None)` is a private room whose secret is not on this device.
fn action_secret(room_data: &crate::room_data::RoomData) -> Option<Option<([u8; 32], u32)>> {
    room_data.is_private().then(|| {
        room_data
            .get_secret()
            .map(|(secret, version)| (*secret, version))
    })
}

/// The secret a new body in `room` is sealed under, given `action_secret`'s
/// answer for the room: `Ok(None)` in a public room, which seals nothing.
///
/// Every message this device authors goes through here before it is sealed:
/// a send, and an edit, a delete and a reaction, which are sealed messages
/// too (an edit carries new private text). `Err` is why it is not sealed, for
/// the user: the private room's secret is not on this device, or it is older
/// than a version this device has already sealed a message under in `room`
/// (`Outbox::may_seal_at`), which waits for that key as the outbox's own
/// reseal does. A contended outbox read is refused as well, to be tried
/// again: nothing is sealed unchecked.
fn sealing_secret(
    room: &ed25519_dalek::VerifyingKey,
    secret: Option<Option<([u8; 32], u32)>>,
) -> Result<Option<([u8; 32], u32)>, String> {
    let Some(secret) = secret else {
        return Ok(None);
    };
    let Some((secret, version)) = secret else {
        // The composer is not offered without the secret (see
        // `missing_room_secret`); this is the backstop. A public body in a
        // private room is not admitted.
        error!("Not sealed: this private room's secret is not on this device");
        return Err("this private room's key is not on this device".to_string());
    };
    let Ok(outbox) = OUTBOX.try_peek() else {
        warn!("OUTBOX signal busy while sealing; nothing is sent");
        return Err("the room is busy, try again".to_string());
    };
    if !outbox.may_seal_at(room, version) {
        warn!("Not sealed: this device's room key (v{version}) is older than one it already sealed under");
        return Err(outbox::KEY_NOT_YET_HERE.to_string());
    }
    Ok(Some((secret, version)))
}

/// An action's message body: sealed under `seal_under` (the room's secret,
/// checked by `sealing_secret`) in a private room, plain in a public one.
fn action_body(
    action: river_core::room_state::content::ActionContentV1,
    seal_under: Option<([u8; 32], u32)>,
) -> (RoomMessageBody, Option<SealInput>) {
    match seal_under {
        // What `RoomMessageBody::{edit, delete, reaction, remove_reaction}`
        // build: the same encoding, so the same bytes.
        None => (
            RoomMessageBody::Public {
                content_type: river_core::room_state::content::CONTENT_TYPE_ACTION,
                content_version: river_core::room_state::content::ACTION_CONTENT_VERSION,
                data: action.encode(),
            },
            None,
        ),
        Some((secret, version)) => {
            let seal = SealInput::Action(action);
            (seal.seal(&secret, version), Some(seal))
        }
    }
}

/// Seal `actions` (an edit, a delete, or a reaction toggle's one or two)
/// under `room`'s secret as it is now and put them in the outbox as one
/// entry, written as `author_vk` and stamped `acted_at`. From a deferred
/// closure only (it writes `OUTBOX`, as `outbox_commit::submit_now` does).
///
/// The room's secret is read, checked against the version this device last
/// sealed under there (`sealing_secret`) and used, and the entry inserted,
/// in this one synchronous call: nothing can move the room's secret pointer,
/// or raise that version, between the check and the entry existing. Every
/// message of the entry is sealed under that one checked version.
///
/// `Err` is why nothing was queued, for the user. Then nothing is signed,
/// nothing shows early (`pending_effects`), and no sync or wait mark is made.
fn submit_action_now(
    room: ed25519_dalek::VerifyingKey,
    author_vk: ed25519_dalek::VerifyingKey,
    acted_at: std::time::SystemTime,
    label: &'static str,
    actions: Vec<river_core::room_state::content::ActionContentV1>,
    effects: Vec<PendingEffect>,
) -> Result<(), String> {
    // The borrow ends with this block, before the outbox is read or written.
    let (secret, fallback_key, newest) = {
        let Ok(rooms) = ROOMS.try_peek() else {
            warn!("ROOMS signal busy while queueing a {label}; nothing is sent");
            return Err("the room is busy, try again".to_string());
        };
        let Some(room_data) = rooms.map.get(&room) else {
            return Err("the room is no longer here".to_string());
        };
        if room_data.self_verifying_key() != Some(author_vk) {
            return Err("this room's identity changed".to_string());
        }
        (
            action_secret(room_data),
            room_data.signing_key().cloned(),
            crate::util::send_time::newest_message_time(&room_data.room_state, acted_at.into()),
        )
    };
    let newest = newest_for_send(&room, &author_vk, newest, acted_at.into());
    let seal_under = sealing_secret(&room, secret)?;
    let bodies = actions
        .into_iter()
        .map(|action| action_body(action, seal_under))
        .collect();
    let Some(messages) = unsigned_messages_at(room, &author_vk, bodies, acted_at, newest) else {
        return Err("it could not be encoded".to_string());
    };
    info!("Queueing {label} action");
    outbox_commit::submit_now(
        room,
        PendingKind::Action { label, effects },
        author_vk,
        messages,
        fallback_key,
    );
    Ok(())
}

/// Say why a reaction or a delete was not queued (`submit_action_now`): it
/// has no form of its own to show the reason in, as an edit has.
fn report_refused_action(label: &'static str, outcome: Result<(), String>) {
    if let Err(reason) = outcome {
        warn!("The {label} was not queued: {reason}");
        crate::components::toast::show_toast(format!("Your {label} was not sent: {reason}"), None);
    }
}

/// Edit `target_message_id` in `current_room` to `new_text`. From a deferred
/// closure only (`submit_action_now`). `Err` is why the edit was not queued,
/// for the edit form to show beside the text it keeps.
///
/// Takes `current_room` captured synchronously by the edit handler so a room
/// switch before the `defer` runs can never leak the edit into another room.
fn edit_message_now(
    current_room: ed25519_dalek::VerifyingKey,
    target_message_id: MessageId,
    new_text: String,
) -> Result<(), String> {
    if new_text.is_empty() {
        warn!("Edit text is empty");
        return Err("the message is empty".to_string());
    }
    let Some(current_room_data) = room_data_snapshot(current_room) else {
        return Err("the room is busy, try again".to_string());
    };
    let Some(author_vk) = current_room_data.self_verifying_key() else {
        warn!("Cannot edit message: no identity for this room");
        return Err("this device has no identity for this room".to_string());
    };
    let is_private = current_room_data.is_private();
    // Safety net (see the send-path twin): the edit form disables Save when
    // the encoded action exceeds max_message_size. If this fires, the UI gate
    // drifted from the body construction: fix the drift.
    let max_size = current_room_data
        .room_state
        .configuration
        .configuration
        .max_message_size;
    drop(current_room_data);
    let measured = RoomMessageBody::measure_edit(target_message_id.clone(), &new_text, is_private);
    if measured > max_size {
        error!(
            "BUG: over-size edit passed the UI gate ({} encoded bytes, max {}); edit refused",
            measured, max_size
        );
        return Err(format!(
            "the message is too long ({measured} of {max_size} bytes)"
        ));
    }

    use river_core::room_state::content::ActionContentV1;
    let effects = vec![PendingEffect::Edit {
        target: target_message_id.clone(),
        text: new_text.clone(),
    }];
    submit_action_now(
        current_room,
        author_vk,
        get_current_system_time(),
        "edit",
        vec![ActionContentV1::edit(target_message_id, new_text)],
        effects,
    )
}

/// The newest message time a send by `author_vk` in `room` is stamped after: the room's own
/// newest message (`room_newest`), and the author's entries still waiting in the outbox, which the
/// room does not hold yet. Without the second, two sends made before the first lands tie.
fn newest_for_send(
    room: &ed25519_dalek::VerifyingKey,
    author_vk: &ed25519_dalek::VerifyingKey,
    room_newest: Option<river_core::SignedTime>,
    now: river_core::SignedTime,
) -> Option<river_core::SignedTime> {
    let cap = crate::util::send_time::send_cap(now);
    let pending = match OUTBOX.try_peek() {
        Ok(outbox) => outbox.newest_pending_time(room, author_vk, cap),
        Err(_) => {
            warn!("OUTBOX busy while stamping a send; ordering against queued sends is skipped");
            None
        }
    };
    room_newest.max(pending)
}

/// A message by `author_vk` in `room`, with the CBOR bytes its signature
/// will cover and, for a sealed body, what it was sealed from. `None`
/// (logged) if it does not serialize.
///
/// Stamped from `time` (when the user acted) and never restamped: several
/// messages made quickly keep their order however their signatures arrive.
/// Never earlier than `newest` plus a millisecond when `newest` is within
/// `SEND_FUTURE_CAP` ahead of `time` (`util::send_time`, freenet/river#1253),
/// so a reply sorts after what it answers.
fn unsigned_message_at(
    room: ed25519_dalek::VerifyingKey,
    author_vk: &ed25519_dalek::VerifyingKey,
    (content, seal): (RoomMessageBody, Option<SealInput>),
    time: std::time::SystemTime,
    newest: Option<river_core::SignedTime>,
) -> Option<NewMessage> {
    let message = MessageV1 {
        room_owner: MemberId::from(room),
        author: MemberId::from(author_vk),
        content,
        time: crate::util::send_time::send_time(time.into(), newest),
    };
    let mut bytes = Vec::new();
    if let Err(e) = ciborium::ser::into_writer(&message, &mut bytes) {
        error!("Failed to serialize message for signing: {:?}", e);
        return None;
    }
    Some((message, bytes, seal))
}

/// The messages of one entry, in order, each stamped a millisecond after the one
/// before it. With one time for all, the room would order them by hash, and a
/// newcomer at their message limit could keep a reaction swap's removal and lose
/// the new reaction. The first is stamped as `unsigned_message_at` stamps one.
fn unsigned_messages_at(
    room: ed25519_dalek::VerifyingKey,
    author_vk: &ed25519_dalek::VerifyingKey,
    bodies: Vec<(RoomMessageBody, Option<SealInput>)>,
    time: std::time::SystemTime,
    newest: Option<river_core::SignedTime>,
) -> Option<Vec<NewMessage>> {
    let first = crate::util::send_time::send_time(time.into(), newest);
    bodies
        .into_iter()
        .zip(0u64..)
        .map(|(body, i)| {
            let time = first + std::time::Duration::from_millis(i);
            unsigned_message_at(room, author_vk, body, time.into(), None)
        })
        .collect()
}

/// Context for a reply-in-progress (held in a signal)
#[derive(Clone, PartialEq, Debug)]
pub(crate) struct ReplyContext {
    message_id: MessageId,
    author_name: String,
    /// The author's member-ID tag when their name collides (freenet/river#1213).
    /// Display only: the reply's wire snapshot carries `author_name` alone.
    author_tag: Option<String>,
    content_preview: String,
}

/// A group of consecutive messages from the same sender within a time window
#[derive(Clone, PartialEq)]
struct MessageGroup {
    author_id: MemberId,
    author_name: String,
    /// The short member-ID tag shown after the name when another current
    /// member's name folds to the same one (freenet/river#1213), from
    /// [`crate::util::name_collision::NameTags`]. Additive: the ⚠ below is
    /// decided independently.
    author_tag: Option<String>,
    /// The 🛡 shield to show next to this author's name, or `None` for none.
    /// See [`DeputyBadge`] for the predicate and why visibility and the
    /// "can ban you" wording are separate questions.
    author_badge: Option<DeputyBadge>,
    /// The ⚠ impersonation warning for this author, or `None`. Same value, and
    /// therefore the same tier rule and tooltip, the member-list row shows —
    /// both go through
    /// [`crate::components::members::impersonation_warning_for_display`].
    ///
    /// **NOT mutually exclusive with `author_badge`.** A deputy IS warned about
    /// when their name collides with another protected name — two deputies
    /// sharing a name each render 🛡 *and* ⚠ — so both slots can be occupied at
    /// once and the layout must handle it. The warning renders FIRST, and its
    /// tooltip switches wording when the flagged member holds privilege (see
    /// [`ImpersonationWarning::flagged_privilege`]) rather than being
    /// suppressed: suppression is what a deputised sockpuppet wants.
    /// `a_shield_and_a_warning_can_both_render` pins the co-occurrence.
    author_impersonation: Option<ImpersonationWarning>,
    is_self: bool,
    /// The menu offers "Ban newcomer" for this author (set after grouping, from
    /// the room: [`newcomer_ban::can_ban_newcomer`]).
    can_ban_newcomer: bool,
    /// The author is a newcomer (a provisional member): shown with a "new"
    /// badge, the same one the members panel's Newcomers group carries.
    is_newcomer: bool,
    /// What the newcomer marker does for this reader: a label, or the one-click
    /// Sponsor control (`newcomer_sponsor`, freenet/river#1222).
    sponsor_mode: newcomer_sponsor::MarkerMode,
    /// The first message's time, for the day separators. The header's time is
    /// NOT this: it describes the first message still rendered, which a
    /// pending delete can change (see [`header_time_labels`]).
    first_time: DateTime<Utc>,
    messages: Vec<GroupedMessage>,
}

#[derive(Clone, PartialEq)]
struct GroupedMessage {
    content_text: String,
    content_html: String,
    /// Short plain-text excerpt for per-message action button `aria-label`s.
    accessible_snippet: String,
    time: DateTime<Utc>,
    /// The sender's unclamped time, used for display ordering (see
    /// [`NewestKey`]). The clamped `time` still controls presentation and
    /// grouping.
    sent_ms: i64,
    /// True if the sender's timestamp ran ahead of when we received this
    /// message and was clamped back to that arrival time. (It is clamped to
    /// ARRIVAL, not to "now": see [`MessageClock`] for why the render's wall
    /// clock cannot be the target.)
    time_clamped: bool,
    id: String,
    message_id: MessageId,
    edited: bool,
    reactions: HashMap<String, Vec<MemberId>>,
    /// Emoji order from the earliest retained, still-standing reaction.
    reaction_order: Vec<String>,
    /// What the reply-quote strip should render, already resolved against live
    /// room state — see [`ReplyStrip`] and [`resolve_reply_strip`].
    reply_strip: ReplyStrip,
    /// Propagation delay in seconds (send → receive), if known.
    receive_delay_secs: Option<i64>,
}

/// Own messages held back from the network (see `held_marks`).
#[derive(Clone, PartialEq, Default)]
struct HeldMarks {
    ids: HashSet<MessageId>,
    /// The room is in error: they will not go out by themselves.
    not_sent: bool,
}

/// An item in the conversation display — either a message group or an event summary
#[derive(Clone, PartialEq)]
enum DisplayItem {
    Messages(MessageGroup),
    Event(EventSummary),
}

/// Summary of consecutive room events (e.g. joins)
#[derive(Clone, PartialEq)]
struct EventSummary {
    names: Vec<String>,
    id: String,
    last_time: DateTime<Utc>,
    /// The sender's unclamped time, used for display ordering (see
    /// [`NewestKey`]). The clamped `last_time` still controls presentation and
    /// grouping.
    last_sent_ms: i64,
    /// The newest event folded in, for the follow and read rules (see
    /// [`display_item_newest`]).
    last_message_id: MessageId,
}

/// The representative timestamp (ms since epoch) for a display item, used to
/// decide which local calendar day it belongs to for the date separators.
///
/// A single item is attributed to one day, so a group whose messages straddle
/// local midnight (same author within the 5-minute group window, or events
/// within the 1-hour merge window) is placed entirely under its first/last
/// message's day — no divider is rendered mid-group. This is an accepted,
/// self-correcting limitation: the next group on the new day still gets its
/// own divider and each message keeps its own `HH:MM`. Splitting groups at the
/// local-day boundary would push timezone logic into the otherwise
/// timezone-independent `group_messages`, so it is intentionally not done here.
fn display_item_time_ms(item: &DisplayItem) -> i64 {
    match item {
        DisplayItem::Messages(group) => group.first_time.timestamp_millis(),
        DisplayItem::Event(summary) => summary.last_time.timestamp_millis(),
    }
}

/// The newest display message `item` renders: what the follow rule compares,
/// and what the read rule marks when the item is the newest one on screen.
fn display_item_newest(item: &DisplayItem) -> Option<NewestKey> {
    let (time_ms, id) = match item {
        DisplayItem::Messages(group) => {
            let message = group.messages.last()?;
            (message.sent_ms, message.message_id.clone())
        }
        DisplayItem::Event(summary) => (summary.last_sent_ms, summary.last_message_id.clone()),
    };
    Some(NewestKey { time_ms, id })
}

/// The stable per-item key used on the item's rendered root, reused to derive
/// a unique key for the date separator that precedes it.
fn display_item_key(item: &DisplayItem) -> String {
    match item {
        DisplayItem::Messages(group) => group.messages[0].id.clone(),
        DisplayItem::Event(summary) => summary.id.clone(),
    }
}

/// A rendered conversation row: either a day-change date separator or a
/// message/event display item. Separators are flattened into their own rows
/// (rather than emitted as a second root alongside the item) so every row
/// renders as a SINGLE keyed node — otherwise Dioxus takes the list key from
/// the fragment's first root, which would be the keyless separator expression,
/// silently dropping the whole group list to positional diffing and leaking
/// per-group component state on mid-list edits (freenet/river#326).
enum DisplayRow {
    DateSeparator { key: String, label: String },
    Item(DisplayItem),
}

/// What the reply-quote strip should render, resolved against live room state
/// by [`resolve_reply_strip`].
///
/// An enum rather than co-varying `Option` fields plus a flag: the renderer has
/// two mutually exclusive arms, and the freenet "paired `Option` fields that
/// must co-occur" bug pattern is exactly the shape where a later edit sets one
/// half and the strip silently renders wrong (or not at all). Matching on this
/// makes the inconsistent state unrepresentable.
///
/// Distinct from [`ReplyContext`], which is the reply-in-progress the composer
/// holds while the user is writing a reply.
#[derive(Clone, Debug, Default, PartialEq)]
enum ReplyStrip {
    /// Not a reply — no strip at all. Also the "still decrypting" state, which
    /// must look like nothing rather than like a failure.
    #[default]
    NotAReply,
    /// A reply whose quoted message could not be read back from room state.
    Unavailable,
    /// A quote verified against the message it quotes. Every field is re-read
    /// from that message; nothing here comes from the replier's snapshot.
    Quote {
        /// Current nickname of the quoted message's ACTUAL author.
        author: String,
        /// Current text of the quoted message, mention-resolved and truncated.
        preview: String,
        /// Quoted message id, used to scroll to the original.
        target_id: MessageId,
    },
}

/// Resolve a message's reply quote against LIVE room state, showing it only
/// when the quoted message is actually still there.
///
/// `ReplyContentV1.target_author_name` / `.target_content_preview` are a
/// snapshot written and signed by the REPLIER; the contract validates neither,
/// so the snapshot is trustworthy only while the quoted message can be re-read
/// from room state. Rendering it unconditionally lets the quoted text outlive
/// the message it quotes:
///
///   * BANNED author — the motivating case. An ENFORCED ban removes the member,
///     which makes `post_apply_cleanup` purge their messages (step 5b) AND
///     their `member_info` record, so their abusive text would otherwise
///     survive verbatim in every reply that quoted it. This CANNOT be keyed on
///     looking the quoted author up in `bans`: the snapshot carries no
///     `MemberId` (only a name string), `MessageId` is `fast_hash(signature)`
///     and so is not invertible, and a banned member has no nickname left
///     anywhere in state to match the name against. Absence of the quoted
///     message is the only observable, so that is what this keys on. (The same
///     purge applies to any member removed from the room, e.g. by
///     inactivity-prune — the ban is just the case that matters.)
///   * DELETED target — deleting a message should remove its text from the
///     room, quotes of it included.
///   * FORGED snapshot — any member can post a reply naming an arbitrary author
///     and arbitrary "quoted" text with a `target_message_id` that points at
///     nothing, or at a message somebody else wrote.
///
/// The cost is that a target which merely aged out of the bounded
/// `recent_messages` window (`max_recent_messages`, default 100 and
/// owner-configurable) also loses its preview. That is deliberate and is why
/// the placeholder wording is neutral: absence cannot distinguish a ban from an
/// ordinary aged-out message, so the UI must not claim "banned".
///
/// A tempting discriminator is the timestamp — if the oldest retained message
/// is NEWER than the reply, the target provably fell out of the window rather
/// than being purged. Do NOT use it: `MessageV1::time` is self-signed and
/// unvalidated, so an ally of a banned member could backdate a reply to force
/// that branch and resurrect the text.
///
/// The strip therefore renders ENTIRELY from live state or not at all — when
/// the target is readable, both its text and its attribution are re-read from
/// it, so edits and renames propagate and neither half of the replier-supplied
/// snapshot is ever displayed.
fn resolve_reply_strip(
    content: &RoomMessageBody,
    messages_state: &MessagesV1,
    member_info: &MemberInfoV1,
    secrets: &HashMap<u32, [u8; 32]>,
    member_names: &HashMap<MemberId, String>,
) -> ReplyStrip {
    use river_core::room_state::content::CONTENT_TYPE_REPLY;

    let Some(target_id) = extract_reply_target_id(content, secrets) else {
        // We could not decode the reply at all.
        //
        // "Still decrypting" is NOT "unavailable" — see `pending_decryption`.
        // Otherwise this is a REPLY we cannot read (`content_type` is cleartext
        // even on the `Private` variant, and a public body can carry undecodable
        // `data`), so say so rather than silently dropping the strip. riverctl
        // reports the same for the same inputs.
        return if pending_decryption(content, secrets)
            || content.content_type() != CONTENT_TYPE_REPLY
        {
            ReplyStrip::NotAReply
        } else {
            ReplyStrip::Unavailable
        };
    };

    let target = messages_state
        .messages
        .iter()
        .find(|m| m.id() == target_id)
        // Mirror `display_messages()` and then some: `messages` retains
        // soft-deleted messages and action messages, and events render as a
        // merged summary rather than a `msg-{id}` row. None of those is a
        // quotable message.
        //
        // The event filter is load-bearing, not tidiness: an EVENT is editable
        // by its author (`rebuild_actions_state_with_decrypted` excludes only
        // `is_action()` from `message_authors`), and `effective_text` consults
        // `edited_content` BEFORE any content-type decode. So without this a
        // member could post a join event, edit it to arbitrary text, and quote
        // it — surfacing text that is rendered nowhere else in the app, since
        // events render through `event_summary_parts`. Do NOT drop this filter.
        // Quoting an action or event would also aim scroll-to-original at a
        // `msg-{id}` element that never exists.
        .filter(|target_msg| {
            !messages_state.is_deleted(&target_id)
                && !target_msg.message.content.is_action()
                && !target_msg.message.content.is_event()
        });
    let Some(target_msg) = target else {
        return ReplyStrip::Unavailable;
    };

    let Some(text) = target_plaintext(messages_state, target_msg, secrets) else {
        return if pending_decryption(&target_msg.message.content, secrets) {
            ReplyStrip::NotAReply
        } else {
            ReplyStrip::Unavailable
        };
    };

    // Attribute to the CURRENT nickname of the message's ACTUAL author rather
    // than the snapshot's `target_author_name`, which can name anyone and does
    // not track renames. Routed through the same `canonical()` lookup the
    // message header uses, so a member with duplicate `member_info` records
    // cannot be labelled one way in the quote and another way on their own
    // message.
    let author = resolve_member_nickname(member_info, target_msg.message.author, secrets);

    ReplyStrip::Quote {
        author,
        // Clean the preview for display: resolve @mention tokens to plain
        // `@name` (current nickname) and strip markdown, so the quote reads as
        // plain text rather than showing raw `@[name](rv:id)` / `**` /
        // `[text](url)` syntax. Truncate after cleaning.
        preview: clean_reply_preview(&text, member_names)
            .chars()
            .take(100)
            .collect::<String>(),
        target_id,
    }
}

/// Whether an unreadable private body is merely WAITING on the room secrets
/// rather than genuinely unreadable.
///
/// `RoomData.secrets` is `#[serde(skip)]`, so every cold start of an
/// established private room transiently holds NO secrets until
/// `repopulate_secrets_from_state` rehydrates them from the encrypted blobs.
/// (Transient is the motivating case, not the only one: a public room always
/// has no secrets, and any member of one can post a `Private` body — nothing
/// rejects it — flipping this to true for everyone. The failure mode is benign,
/// since both branches render zero attacker-supplied text; all it can suppress
/// is the "unavailable" marker.)
/// In that window nothing is verifiable and nothing is being hidden (the
/// snapshot is unreadable too), so the strip must render as if the message
/// simply were not a reply — flashing "Original message unavailable" over every
/// reply on every page load is the alarming-placeholder failure that
/// freenet/river#284 was filed to remove. The message body itself takes the
/// same view, rendering a calm "Decrypting messages".
///
/// The discriminator is deliberately "no secrets AT ALL", not "this version is
/// missing": a rotated-past version is genuinely unavailable and must keep
/// showing the placeholder.
fn pending_decryption(content: &RoomMessageBody, secrets: &HashMap<u32, [u8; 32]>) -> bool {
    matches!(content, RoomMessageBody::Private { .. }) && secrets.is_empty()
}

/// The quoted message's plaintext, or `None` when it genuinely cannot be read.
///
/// Deliberately NOT `decrypt_message_content`: that returns user-facing
/// diagnostics on a missing secret or a failed decrypt ("[Encrypted message -
/// secret v2 unavailable]", "Decrypting messages — this should only take a
/// moment..."), and quoting one of those would render machine copy as if it
/// were the quoted author's words — while reporting the quote as verified. A
/// private target we cannot decrypt has not been re-read, so it must fall
/// through to the neutral placeholder like any other unreadable target.
fn target_plaintext(
    messages_state: &MessagesV1,
    target: &AuthorizedMessageV1,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<String> {
    use river_core::room_state::content::{
        ReplyContentV1, TextContentV1, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT,
    };

    // An edit supersedes the body, and reaches `actions_state` already
    // decrypted (`RoomData::rebuild_private_actions_state`). Falls back to the
    // public body text, which is `None` for a private message.
    if let Some(text) = messages_state.effective_text(target) {
        return Some(text);
    }

    let RoomMessageBody::Private {
        content_type,
        ciphertext,
        nonce,
        secret_version,
        ..
    } = &target.message.content
    else {
        return None;
    };
    let secret = secrets.get(secret_version)?;
    let plaintext =
        crate::util::ecies::decrypt_with_symmetric_key(secret, ciphertext.as_slice(), nonce)
            .ok()?;
    // Adding a content type? Add it here, to riverctl's mirror
    // `decrypt_private_quote_text`, and (for a public body) to
    // `DecodedContent::as_text` — otherwise replies quoting it render the
    // "unavailable" placeholder even on a client that supports it.
    match *content_type {
        CONTENT_TYPE_TEXT => TextContentV1::decode(&plaintext).ok().map(|c| c.text),
        CONTENT_TYPE_REPLY => ReplyContentV1::decode(&plaintext).ok().map(|r| r.text),
        _ => None,
    }
}

/// A member's current nickname, decrypted when the room is private and
/// sanitised for display.
///
/// Routes through [`MemberInfoV1::canonical`] rather than a pre-collected
/// `member_id -> name` map: River accepts duplicate `member_info` records until
/// `post_apply_cleanup` dedups them, and a raw `.collect()` keeps whichever
/// record happens to come last. Every by-id read must agree on the canonical
/// (highest-rank) record.
///
/// The sanitisation is [`crate::util::display_name::display_nickname`], which
/// strips emoji so a nickname cannot forge the 🛡 deputy badge rendered beside
/// it. Every nickname that reaches the screen goes through it.
fn resolve_member_nickname(
    member_info: &MemberInfoV1,
    member_id: MemberId,
    secrets: &HashMap<u32, [u8; 32]>,
) -> String {
    member_info
        .canonical(member_id)
        .map(|ami| display_nickname(&ami.member_info.preferred_nickname, secrets))
        .unwrap_or_else(|| crate::util::display_name::UNKNOWN_MEMBER.to_string())
}

/// How far a sender's timestamp may run ahead of when we received the message
/// before we stop believing it.
///
/// Not zero. The clamp target used to be `Utc::now()` at render time, which
/// carried the whole propagation delay as implicit slack; the target is now
/// arrival time, which has none, so a bare `>` would flag EVERY message from
/// any peer whose clock is a few seconds fast — and a few seconds of skew
/// between two ordinary machines is normal. A minute is roughly where the
/// rendered `HH:MM` would start disagreeing with reality, which is the point at
/// which telling the reader the timestamp is untrustworthy earns its keep.
/// DM threads clamp by the same tolerance (`dm_thread_modal::shown_dm_secs`).
pub(crate) const CLOCK_SKEW_TOLERANCE_SECS: i64 = 60;

/// What a grouping pass knows about time.
///
/// Both fields are read once for the whole pass. That is the point: reading
/// the clock per message made the grouping of a clock-skewed message depend on
/// exactly when the render happened, so it changed under the reader.
#[derive(Clone, Copy)]
struct MessageClock<'a> {
    /// When this client first saw each message — see [`ReceiveTimes`].
    receive_times: &'a ReceiveTimes,
    /// Clamp target for a message with no recorded arrival time.
    fallback_now: DateTime<Utc>,
}

impl MessageClock<'_> {
    /// The latest time `message_id` is allowed to claim.
    fn clamp_target(&self, message_id: &MessageId) -> DateTime<Utc> {
        first_seen_ms(self.receive_times, message_id)
            .and_then(|ms| DateTime::<Utc>::from_timestamp_millis(ms as i64))
            .unwrap_or(self.fallback_now)
    }
}

/// Group consecutive messages from the same sender within 5 minutes,
/// and summarize consecutive event messages (e.g. joins).
///
/// A message whose sender-supplied timestamp runs ahead of when we received it
/// (a skewed remote clock) is clamped, because an hour-ahead timestamp would
/// otherwise group and date-separate as if it were an hour in the future — and
/// would then move again on every single render, since the old clamp target was
/// `Utc::now()` read fresh inside this loop. (Nothing here sorts: the display
/// order is the stored order, via `display_messages`.) Clamping to when THIS
/// client first saw the message
/// (`RECEIVE_TIMES`, first-seen-wins and persisted in localStorage) makes the
/// result idempotent: the same input produces the same grouping on every
/// render, which is what `2cb49ec11` set out to do. `fallback_now` covers a
/// message with no recorded arrival — the same behaviour as before, but read
/// once for the whole pass rather than once per message.
fn group_messages(
    messages_state: &MessagesV1,
    member_info: &MemberInfoV1,
    // `None` when this build holds no locally-known identity for the room.
    // Every message still renders; the identity-relative cosmetics (the
    // own name colour, the "mention of you" chip highlight)
    // degrade to "not me". Never a mis-attribution: an unknown identity
    // matches nobody.
    self_member_id: Option<MemberId>,
    secrets: &HashMap<u32, [u8; 32]>,
    member_names: &HashMap<MemberId, String>,
    // Which members show a 🛡 shield in THIS viewer's conversation, built once
    // per render by `deputy_badges_for_viewer`. Absent ⇒ no shield.
    deputy_badges: &HashMap<MemberId, DeputyBadge>,
    // The ⚠ impersonation checker for this viewer, built once per render by
    // `impersonation_checker_for_viewer` — passed in rather than built here so
    // the protected set is folded once, not once per call.
    impersonation: &ImpersonationChecker,
    // The room owner, so an author line can tell whether the member it is
    // flagging holds privilege themselves — see `privilege_in_view`.
    owner_id: MemberId,
    // Member-ID tags for names that collide (freenet/river#1213), built once
    // per render by `name_tags_for_room`.
    name_tags: &NameTags<MemberId>,
    clock: MessageClock<'_>,
) -> Vec<DisplayItem> {
    let mut items: Vec<DisplayItem> = Vec::new();
    let group_threshold = Duration::from_secs(5 * 60); // 5 minutes
    let reaction_ranks = reaction_order::reaction_ranks_for(messages_state, secrets);

    // Names as shown in mention chips and reply quotes: with their tag when
    // they collide. The caller's `member_names` stays bare, because the
    // composer writes names from it into the wire format.
    let tagged_names: HashMap<MemberId, String>;
    let member_names = if name_tags.is_empty() {
        member_names
    } else {
        tagged_names = member_names
            .iter()
            .map(|(id, name)| (*id, tagged(name, name_tags.get(*id))))
            .collect();
        &tagged_names
    };
    // Inputs to the per-message HTML cache (see MESSAGE_HTML_CACHE). The member
    // fingerprint is computed once per render, not per message, over the
    // tagged names, so a tag appearing or going re-renders the chips.
    let members_fp = member_names_fingerprint(member_names);
    let mut seen_message_ids: std::collections::HashSet<MessageId> =
        std::collections::HashSet::new();

    // Only iterate over displayable messages (non-deleted, non-action)
    for message in messages_state.display_messages() {
        let author_id = message.message.author;
        let message_id = message.id();
        let raw_time = crate::util::utc_datetime(message.message.time);
        let sent_ms = raw_time.timestamp_millis();
        // Clamp target: when we first saw it, else the pass-wide "now".
        let clamp_to = clock.clamp_target(&message_id);
        // `checked_add_signed` rather than `+`: `clamp_to` can come from
        // persisted storage, and chrono's `Add` panics at the end of its range.
        let time_clamped = clamp_to
            .checked_add_signed(chrono::Duration::seconds(CLOCK_SKEW_TOLERANCE_SECS))
            .is_some_and(|limit| raw_time > limit);
        let message_time = if time_clamped { clamp_to } else { raw_time };

        let author_name = resolve_member_nickname(member_info, author_id, secrets);

        // Handle event messages (join, etc.) — summarize consecutive events within 1 hour
        if message.message.content.is_event() {
            let msg_id_str = format!("{:?}", message_id.0);
            let event_group_threshold = Duration::from_secs(60 * 60);
            let should_merge = matches!(items.last(), Some(DisplayItem::Event(ref s))
                if (message_time - s.last_time).to_std().unwrap_or(Duration::MAX) < event_group_threshold);
            if should_merge {
                if let Some(DisplayItem::Event(ref mut summary)) = items.last_mut() {
                    summary
                        .names
                        .push(tagged(&author_name, name_tags.get(author_id)));
                    summary.last_time = message_time;
                    summary.last_sent_ms = sent_ms;
                    summary.last_message_id = message_id;
                }
            } else {
                items.push(DisplayItem::Event(EventSummary {
                    names: vec![tagged(&author_name, name_tags.get(author_id))],
                    id: msg_id_str,
                    last_time: message_time,
                    last_sent_ms: sent_ms,
                    last_message_id: message_id,
                }));
            }
            continue;
        }

        // Get effective content (may be edited)
        // effective_text returns edited content if available, or decoded public text
        // For encrypted messages, it returns None and we need to decrypt
        let content_text = messages_state
            .effective_text(message)
            .unwrap_or_else(|| decrypt_message_content(&message.message.content, secrets));
        seen_message_ids.insert(message_id.clone());
        let (content_html, accessible_snippet) = render_message_html_and_snippet_cached(
            &message_id,
            &content_text,
            member_names,
            members_fp,
            self_member_id,
        );
        // With no locally-known identity nothing is "self", so every group
        // renders as someone else's rather than claiming an author.
        let is_self = Some(author_id) == self_member_id;

        // Get edited status and reactions
        let edited = messages_state.is_edited(&message_id);
        let reactions = messages_state
            .reactions(&message_id)
            .cloned()
            .unwrap_or_default();

        let reaction_order =
            reaction_order::order_reactions(&reactions, reaction_ranks.get(&message_id));

        // Resolve the reply quote (if any) against live room state.
        let mut reply_strip = resolve_reply_strip(
            &message.message.content,
            messages_state,
            member_info,
            secrets,
            member_names,
        );
        tag_reply_author(&mut reply_strip, messages_state, name_tags);

        // Look up propagation delay (send time → receive time)
        let receive_delay_secs = get_delay_secs_from(clock.receive_times, &message_id, sent_ms);

        let grouped_message = GroupedMessage {
            content_text: content_text.clone(),
            content_html,
            accessible_snippet,
            time: message_time,
            sent_ms,
            time_clamped,
            id: format!("{:?}", message_id.0),
            message_id,
            edited,
            reactions,
            reaction_order,
            reply_strip,
            receive_delay_secs,
        };

        // Check if we should add to the last message group
        let should_group = match items.last() {
            Some(DisplayItem::Messages(last_group)) => {
                last_group.author_id == author_id
                    && (message_time - last_group.messages.last().unwrap().time)
                        .to_std()
                        .unwrap_or(Duration::MAX)
                        < group_threshold
            }
            _ => false,
        };

        if should_group {
            if let Some(DisplayItem::Messages(ref mut group)) = items.last_mut() {
                group.messages.push(grouped_message);
            }
        } else {
            // Once per GROUP, not once per message: consecutive messages from
            // one author share a header, so the warning is a property of the
            // group.
            //
            // `author_id` is the id of the member whose NAME is on this line.
            // Passing `self_member_id` compiles and passes every behavioural
            // test while putting ⚠ on the genuine owner and every genuine
            // moderator; the argument is pinned by
            // `impersonation_warning_is_wired_into_every_render_surface`.
            let author_impersonation = impersonation_warning_for_display(
                impersonation,
                author_id,
                &author_name,
                privilege_in_view(author_id, owner_id, deputy_badges),
            );
            items.push(DisplayItem::Messages(MessageGroup {
                author_id,
                author_name,
                author_tag: name_tags.get(author_id).map(str::to_owned),
                author_badge: deputy_badges.get(&author_id).cloned(),
                author_impersonation,
                is_self,
                can_ban_newcomer: false,
                is_newcomer: false,
                sponsor_mode: newcomer_sponsor::MarkerMode::Inert,
                first_time: message_time,
                messages: vec![grouped_message],
            }));
        }
    }

    // Evict cached HTML for messages that are no longer visible so the cache
    // stays bounded to the current room's message set.
    prune_message_html_cache(&seen_message_ids);

    items
}

/// Add the quoted author's member-ID tag to a reply strip's attribution when
/// their name collides (freenet/river#1213), the same tag their own author
/// line carries.
fn tag_reply_author(
    strip: &mut ReplyStrip,
    messages_state: &MessagesV1,
    name_tags: &NameTags<MemberId>,
) {
    if name_tags.is_empty() {
        return;
    }
    if let ReplyStrip::Quote {
        author, target_id, ..
    } = strip
    {
        let tag = messages_state
            .messages
            .iter()
            .find(|m| m.id() == *target_id)
            .and_then(|m| name_tags.get(m.message.author));
        if tag.is_some() {
            *author = tagged(author, tag);
        }
    }
}

/// What a message's time shows, wherever it shows: beside the author's name on
/// a group's first row, or in a continuation row's gutter. Both go through
/// [`time_labels`], so the two places never describe a message differently.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TimeLabels {
    /// `HH:MM` in the viewer's timezone, marked `~` when clamped.
    shown: String,
    /// The tooltip: the full local date and time, then why it may be off.
    title: String,
    /// The shown time in RFC 3339 (UTC), for `<time datetime>`.
    datetime: String,
    /// The sender's clock ran ahead, so the time shown is the arrival time.
    clamped: bool,
}

/// The labels for one message shown at `time`: `clamped` when the sender's
/// timestamp was pulled back to its arrival, `delay_secs` the propagation
/// delay when it is known.
fn time_labels(time: DateTime<Utc>, clamped: bool, delay_secs: Option<i64>) -> TimeLabels {
    let ms = time.timestamp_millis();
    let full = format_utc_as_full_datetime(ms);
    let title = if clamped {
        format!(
            "{full} (sender's clock may be ahead of yours — their timestamp was later \
             than when this message reached you, so the time shown is when it \
             arrived)"
        )
    } else if let Some(secs) = delay_secs {
        format!("{full} (received after {} delay)", format_delay(secs))
    } else {
        full
    };
    let local = format_utc_as_local_time(ms);
    TimeLabels {
        shown: if clamped { format!("~{local}") } else { local },
        title,
        datetime: time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        clamped,
    }
}

/// One message's own time, clamp and delay: a continuation row's gutter time.
fn row_time_labels(message: &GroupedMessage) -> TimeLabels {
    time_labels(
        message.time,
        message.time_clamped,
        message.receive_delay_secs,
    )
}

/// The time beside a group's author name: the first message it RENDERS, not
/// the group. A later message's clamp is that message's own, and a pending
/// delete (`pending_effects.rs`, applied after grouping) can remove the first
/// message, so nothing cached at grouping describes the header. `None` only
/// for an empty group, which is never rendered.
fn header_time_labels(group: &MessageGroup) -> Option<TimeLabels> {
    group.messages.first().map(row_time_labels)
}

/// A join notice's names (shown in the secondary colour) and the text after
/// them: "Alice joined", "Alice and Bob joined", "3 people joined".
fn event_summary_parts(names: &[String]) -> (Vec<String>, String) {
    match names.len() {
        1 | 2 => (names.to_vec(), " joined".to_string()),
        n => (Vec::new(), format!("{n} people joined")),
    }
}

/// Who a folded join notice stands for, in join order: "Alice, Bob, Carol".
fn join_names_list(names: &[String]) -> String {
    names.join(", ")
}

/// The message body's readable text, or `None` when the body is private and
/// cannot be read at all — either its secret version is missing, or the
/// secret we hold for that version does not decrypt it.
///
/// [`decrypt_message_content`] answers the same question but substitutes a
/// human-readable PLACEHOLDER in those cases, which is right for rendering
/// and wrong for anything that then INSPECTS the text: a mention scan over
/// `"[Encrypted message: 42 bytes, v2]"` finds no mention and reads as a
/// confident "not a mention". Callers that need to tell "no mention" from
/// "could not look" must use this (freenet/river#500).
pub(crate) fn try_decrypt_message_content(
    content: &RoomMessageBody,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<String> {
    use river_core::room_state::content::{
        ReplyContentV1, TextContentV1, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT,
    };

    match content {
        // A public body has no secret to be missing, so it is never
        // "unreadable" in the sense this function is about. (A corrupt or
        // forward-incompatible public payload still yields
        // `to_string_lossy()`'s placeholder rather than `None` — nothing can
        // make that body readable later, so there is no transient state to
        // distinguish.)
        RoomMessageBody::Public { .. } => Some(decrypt_message_content(content, secrets)),
        RoomMessageBody::Private {
            content_type,
            ciphertext,
            nonce,
            secret_version,
            ..
        } => {
            use crate::util::ecies::decrypt_with_symmetric_key;
            let secret = secrets.get(secret_version)?;
            let plaintext =
                decrypt_with_symmetric_key(secret, ciphertext.as_slice(), nonce).ok()?;
            if *content_type == CONTENT_TYPE_TEXT {
                if let Ok(text_content) = TextContentV1::decode(&plaintext) {
                    return Some(text_content.text);
                }
            }
            if *content_type == CONTENT_TYPE_REPLY {
                if let Ok(reply) = ReplyContentV1::decode(&plaintext) {
                    return Some(reply.text);
                }
            }
            Some(String::from_utf8_lossy(&plaintext).to_string())
        }
    }
}

pub(crate) fn decrypt_message_content(
    content: &RoomMessageBody,
    secrets: &HashMap<u32, [u8; 32]>,
) -> String {
    use river_core::room_state::content::{
        ReplyContentV1, TextContentV1, CONTENT_TYPE_ACTION, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT,
    };

    match content {
        RoomMessageBody::Public {
            content_type, data, ..
        } => {
            // Action messages - display as action description
            if *content_type == CONTENT_TYPE_ACTION {
                return content.to_string_lossy();
            }
            // Text messages - decode and return text
            if *content_type == CONTENT_TYPE_TEXT {
                if let Ok(text_content) = TextContentV1::decode(data) {
                    return text_content.text;
                }
            }
            // Reply messages - decode and return reply text
            if *content_type == CONTENT_TYPE_REPLY {
                if let Ok(reply) = ReplyContentV1::decode(data) {
                    return reply.text;
                }
            }
            // Unknown content type
            content.to_string_lossy()
        }
        RoomMessageBody::Private { secret_version, .. } => {
            // The read itself lives in `try_decrypt_message_content`, so there
            // is ONE definition of "what does this body say". Everything below
            // is the placeholder to render when it says nothing.
            if let Some(text) = try_decrypt_message_content(content, secrets) {
                return text;
            }
            if secrets.contains_key(secret_version) {
                // We hold a secret at this version and it did not decrypt the
                // body — a wrong key, which `repopulate_secrets_from_state`
                // overwrites from the owner-signed blob when it arrives.
                content.to_string_lossy()
            } else if secrets.is_empty() {
                // Issue freenet/river#284: when the in-memory `secrets`
                // map is empty for a private room, the diagnostic
                // placeholder ("[Encrypted message - secret vN not
                // available (have: [])]") is alarming and looked like
                // data loss, even though the only fix is "wait a few
                // seconds for sync." Render a calm muted-text message
                // instead. Once any secret arrives the branch above
                // (or the rotation fallback) will decrypt the actual
                // content.
                //
                // Wording note (PR #286): the
                // `secrets` map is `#[serde(skip)]`, so EVERY cold-start
                // of an established private room transiently lands
                // here until `repopulate_secrets_from_state` rehydrates
                // it from the encrypted blobs. So the wording must
                // work for BOTH first-time joiners (who really are
                // waiting on a delegate back-fill) AND established
                // members reloading the tab. "Decrypting messages" is
                // accurate for both; an earlier version of this branch
                // said "Decrypting your invitation" which was wrong for
                // the reload case.
                "Decrypting messages — this should only take a moment.".to_string()
            } else {
                // We have SOME secrets but not the one this message
                // was encrypted under. This is the older-message case
                // (rotated past) rather than the sync-window case.
                // Keep the placeholder neutral and informative without
                // dumping the full version list — the diagnostic detail
                // belongs in a debug-only path, not user-facing copy.
                format!(
                    "[Encrypted message - secret v{} unavailable]",
                    secret_version
                )
            }
        }
    }
}

/// The id of the message this reply quotes, or `None` if it is not a reply (or
/// cannot be decoded).
///
/// Deliberately returns ONLY the id. `ReplyContentV1` also carries
/// `target_author_name` and `target_content_preview` — a snapshot written and
/// signed by the REPLIER and validated by nothing — and the whole point of
/// `resolve_reply_strip` is that neither is ever rendered. Not returning them
/// makes that structural instead of a convention every caller has to honour.
pub(crate) fn extract_reply_target_id(
    content: &RoomMessageBody,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<MessageId> {
    use river_core::room_state::content::{ReplyContentV1, CONTENT_TYPE_REPLY};

    match content {
        RoomMessageBody::Public {
            content_type, data, ..
        } if *content_type == CONTENT_TYPE_REPLY => ReplyContentV1::decode(data)
            .ok()
            .map(|r| r.target_message_id),
        RoomMessageBody::Private {
            content_type,
            ciphertext,
            nonce,
            secret_version,
            ..
        } if *content_type == CONTENT_TYPE_REPLY => {
            use crate::util::ecies::decrypt_with_symmetric_key;
            secrets
                .get(secret_version)
                .and_then(|secret| {
                    decrypt_with_symmetric_key(secret, ciphertext.as_slice(), nonce).ok()
                })
                .and_then(|plaintext| ReplyContentV1::decode(&plaintext).ok())
                .map(|r| r.target_message_id)
        }
        _ => None,
    }
}

/// The room's newest display message, as the follow rule compares it. Ordered
/// by the sender's unclamped time, then id: display order (the clamped time is
/// for presentation and grouping only), so a later message, a message folding
/// into the last author's group and a join folding into the trailing event
/// summary all compare greater; a deletion of the newest compares less, and an edit equal.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct NewestKey {
    time_ms: i64,
    id: MessageId,
}

/// The [`NewestKey`] of the last display item, if any.
#[cfg(test)]
fn newest_key(items: &[DisplayItem]) -> Option<NewestKey> {
    items.last().and_then(display_item_newest)
}

/// The value `cache` holds, only if it was stored for `room`: what a
/// contended read stands in with, or a reply target, is never another room's.
fn value_for_room<K: PartialEq, T: Clone>(cache: &Option<(K, T)>, room: &K) -> Option<T> {
    cache
        .as_ref()
        .filter(|(cached, _)| cached == room)
        .map(|(_, value)| value.clone())
}

/// The `message_groups` memo's value: the room's display items, self's member
/// id, the member names, the impersonation checker, the deputy badges, the
/// owner's member id and the member-ID tags for colliding names. Shared, so the contended-read
/// cache costs a pointer, not a copy of every rendered message.
type MessageGroupsValue = Rc<(
    Vec<DisplayItem>,
    Option<MemberId>,
    HashMap<MemberId, String>,
    ImpersonationChecker,
    HashMap<MemberId, DeputyBadge>,
    MemberId,
    std::rc::Rc<NameTags<MemberId>>,
    Option<Rc<newcomer_limit::NewcomerEviction>>,
)>;

/// The two affordances the no-room screen must offer in EVERY load state
/// (freenet/river#509).
///
/// * The #159 invite link. A brand-new user has `room_count == 0`,
///   so they are in an unresolved state for the whole load window; putting the
///   link only on the resolved screen would hide their one concrete next step
///   for exactly as long as they need it. On the website it goes to /try/,
///   whose button opens the room there: the quickstart button opens River on
///   localhost:7509, a dead end for a visitor without Freenet. `host` tells
///   /try/ which hostname to open, because the browser keeps one identity per
///   hostname and `noreferrer` hides where the visitor came from.
/// * The connection pill. On mobile the rooms rail is `display:none`, so this
///   is the only copy of it a phone user can see (Bug #5, Ivvor 2026-05-17).
///   It matters most in the unresolved states: a node that never connects
///   leaves `ROOMS_LOAD_STATE` at its `Loading` default forever, because
///   `begin_load_attempt` — which arms the 60s backstop — runs only after a
///   successful connect. Without the pill that user watches loading dots with
///   nothing on screen saying the socket is down. It is also what makes the
///   failed state's "Check your connection and try again" actionable.
///
/// One component so the three unresolved arms and the Welcome arm cannot drift.
#[component]
fn NoRoomFooter(
    /// The Welcome screen's extra ways in, which the loading states leave out.
    #[props(default)]
    more: bool,
) -> Element {
    rsx! {
        OfficialInviteLink {}
        if more {
            OwnRoomOrCode {}
        }
        div { class: "mt-8 md:hidden",
            crate::components::members::ConnectionStatusIndicator {}
        }
    }
}

/// Classes for the header description. Collapsed is one line: `truncate`
/// clips it horizontally and `max-h-[calc(1lh+4px)]` vertically, so a list,
/// a heading or a hard break cannot grow the header either. The 4px lets a
/// line made taller by inline code or an emoji (17-19px against a 16px line,
/// measured) without reaching the clamp. A list, a list item or a hard break
/// is taller than that, so it reaches the clamp and gets the chevron
/// (`header_description_overflows`). A heading alone renders at the header's
/// font size and fits. Expanded wraps and scrolls
/// so a long description stays in the header instead of pushing the messages
/// off the screen (freenet/river#718).
pub(crate) fn room_description_class(expanded: bool, interactive: bool) -> &'static str {
    match (expanded, interactive) {
        (true, _) => {
            "prose prose-sm dark:prose-invert max-w-none text-xs text-text-muted [&>p]:m-0 break-words cursor-pointer max-h-48 overflow-y-auto"
        }
        (false, true) => {
            "prose prose-sm dark:prose-invert max-w-none text-xs text-text-muted truncate max-h-[calc(1lh+4px)] [&>*]:m-0 [&>p]:inline cursor-pointer"
        }
        (false, false) => {
            "prose prose-sm dark:prose-invert max-w-none text-xs text-text-muted truncate max-h-[calc(1lh+4px)] [&>*]:m-0 [&>p]:inline"
        }
    }
}

/// The collapsed header line does not fit its box. Measured on the element
/// itself: a chevron on a line that already fits only makes the header taller
/// (freenet/river#718 review).
fn header_description_element() -> Option<web_sys::Element> {
    web_sys::window()?
        .document()?
        .get_element_by_id("room-header-description")
}

pub(crate) fn header_column_element() -> Option<web_sys::Element> {
    web_sys::window()?
        .document()?
        .get_element_by_id("room-header-column")
}

/// Skip while the description is expanded: wrapping makes it fit, and storing
/// that would hide the chevron on the way back to one line.
fn header_description_is_expanded() -> bool {
    header_description_element()
        .and_then(|element| element.get_attribute("data-expanded"))
        .is_some_and(|value| value == "true")
}

/// The description's computed `max-height` in px, `None` for `none`.
#[cfg(target_arch = "wasm32")]
fn description_max_height_px(element: &web_sys::Element) -> Option<f64> {
    web_sys::window()?
        .get_computed_style(element)
        .ok()??
        .get_property_value("max-height")
        .ok()?
        .strip_suffix("px")?
        .parse()
        .ok()
}

fn header_description_overflows() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        // Both axes, against the box the collapsed class clamps to (see
        // `room_description_class`): a long line overflows sideways, and a
        // list, a list item or a hard break is taller than the clamp. Downwards
        // it counts only once the box has reached the clamp: below it, the
        // box already holds the whole line, and the 1-3px `scrollHeight`
        // reports past it is an inline box (inline code) hanging below the
        // line box, not text the clamp hides. The 1px slack: a flex item at a
        // fractional size can round a pixel apart and look truncated when it
        // fits.
        return header_description_element().is_some_and(|element| {
            let sideways = element.scroll_width() > element.client_width() + 1;
            let clamped = description_max_height_px(&element)
                .is_some_and(|max| f64::from(element.client_height()) + 1.0 >= max);
            sideways || clamped && element.scroll_height() > element.client_height() + 1
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

fn description_click_is_link(evt: &dioxus_core::Event<MouseData>) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        return evt
            .data()
            .downcast::<web_sys::MouseEvent>()
            .and_then(|mouse| mouse.target())
            .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
            .and_then(|element| element.closest("a").ok().flatten())
            .is_some();
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = evt;
        false
    }
}

fn description_click_is_multi(evt: &dioxus_core::Event<MouseData>) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        return evt
            .data()
            .downcast::<web_sys::MouseEvent>()
            .is_some_and(|mouse| mouse.detail() >= 2);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = evt;
        false
    }
}

fn description_selection_is_collapsed() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|window| window.get_selection().ok().flatten())
            .is_none_or(|selection| selection.is_collapsed())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        true
    }
}

/// How long a mouse or pen click on the description waits before toggling,
/// so that the first click of a double-click (which selects a word) can be
/// cancelled by the second. 500ms is the Windows default double-click time,
/// the longest common default. A finger toggles at once (a double tap does
/// not select a word), and so does the chevron.
const DESCRIPTION_DOUBLE_CLICK_WAIT_MS: u64 = 500;
// The specs override the wait, so pin the shipped value here: anything shorter
// than the Windows default lets a slower double-click toggle under the pointer.
const _: () = assert!(DESCRIPTION_DOUBLE_CLICK_WAIT_MS >= 500);

thread_local! {
    /// Test-only override of [`DESCRIPTION_DOUBLE_CLICK_WAIT_MS`], set by the
    /// `setDescriptionClickWaitMs` hook in `test_hooks.rs`, so a spec can make
    /// the wait long enough that it cannot expire during the steps it checks.
    static DESCRIPTION_CLICK_WAIT_OVERRIDE: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

#[allow(dead_code)] // Only the example-data test hooks call it.
pub(crate) fn set_description_click_wait_ms(ms: u64) {
    DESCRIPTION_CLICK_WAIT_OVERRIDE.with(|wait| wait.set(Some(ms)));
}

fn description_click_wait_ms() -> u64 {
    DESCRIPTION_CLICK_WAIT_OVERRIDE
        .with(|wait| wait.get())
        .unwrap_or(DESCRIPTION_DOUBLE_CLICK_WAIT_MS)
}

/// Mark the description with a waiting click's state, so a test can tell
/// "the wait has not ended" from "it ended without toggling": while a click
/// waits, `data-click-pending` holds its number; when that click's wait ends,
/// `data-click-outcome` is `toggled` or `cancelled`. Plain DOM attributes,
/// not rendered state, so they cost no render. Only the example-data build the
/// specs run sets them.
fn mark_description_click(armed: u64, outcome: Option<&str>) {
    if !cfg!(feature = "example-data") {
        return;
    }
    let Some(element) = header_description_element() else {
        return;
    };
    match outcome {
        None => {
            let _ = element.remove_attribute("data-click-outcome");
            let _ = element.set_attribute("data-click-pending", &armed.to_string());
        }
        Some(outcome) => {
            if element.get_attribute("data-click-pending") == Some(armed.to_string()) {
                let _ = element.remove_attribute("data-click-pending");
            }
            let _ = element.set_attribute("data-click-outcome", outcome);
        }
    }
}

pub(crate) fn note_description_overflow(description_overflows: &mut Signal<bool>) {
    if header_description_is_expanded() {
        return;
    }
    let next = header_description_overflows();
    let changed = description_overflows
        .try_read()
        .is_ok_and(|current| *current != next);
    if changed {
        description_overflows.set(next);
    }
}

/// Whether the room banner's `SYNC_INFO` read is to fail this time. Never,
/// except in the offline test build, where `test_hooks` can make one read
/// fail as a contended `try_read` does, to check the banner recovers.
fn banner_sync_read_fails() -> bool {
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    return crate::test_hooks::take_banner_read_failure();
    #[cfg(not(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync")))]
    false
}

/// Sends `message_text`, which the composer has checked is not empty and
/// within the room's limit, in `room`, the composer's room, as a reply to
/// `reply_ctx` if there is one. `Ok` means the message is queued: it enters
/// the outbox in the `defer` below, before anything the composer defers after
/// this returns, and the composer shows it from there until the room admits
/// it. `Err` is why it was not, for the composer to show beside the draft it
/// keeps.
fn queue_message(
    room: ed25519_dalek::VerifyingKey,
    author: ed25519_dalek::VerifyingKey,
    message_text: String,
    reply_ctx: Option<ReplyContext>,
    on_outcome: impl FnOnce(Result<(), String>) + 'static,
) -> Result<(), String> {
    let Ok(open_room) = CURRENT_ROOM.try_peek().map(|c| c.owner_key) else {
        warn!("CURRENT_ROOM signal busy while sending; the draft is kept");
        return Err("the room is busy, try again".to_string());
    };
    let Some(current_room) = open_room else {
        error!("Cannot send message: no room selected (CURRENT_ROOM is None)");
        return Err("no room is open".to_string());
    };
    // The text and reply target were written in `room`:
    // they are never sent to another one.
    if room != current_room {
        return Err("the room changed, try again".to_string());
    }
    // Read now from ROOMS, not from a render-time capture, so a room
    // or identity change since the last render is seen. Only what a
    // send needs, and the borrow ends here, before the message is
    // built or queued.
    let (identity, secret, max_size, now, newest) = {
        let Ok(rooms) = ROOMS.try_read() else {
            warn!("ROOMS signal busy while sending; the draft is kept");
            return Err("the room is busy, try again".to_string());
        };
        let Some(room_data) = rooms.map.get(&current_room) else {
            error!(
                "Cannot send message: room data not loaded (ROOMS has no entry for current room)"
            );
            return Err("the room is not loaded yet".to_string());
        };
        let Some(identity) = ActionIdentity::of(room_data) else {
            error!("Cannot send message: no identity for this room");
            return Err("this device has no identity for this room".to_string());
        };
        if identity.author_vk != author {
            return Err("this room's identity changed, try again".to_string());
        }
        let now = get_current_system_time();
        (
            identity,
            action_secret(room_data),
            room_data
                .room_state
                .configuration
                .configuration
                .max_message_size,
            now,
            crate::util::send_time::newest_message_time(&room_data.room_state, now.into()),
        )
    };

    // Everything up to the outbox insert is synchronous: the message
    // must show, pending, before anything is awaited
    // (freenet/river#512). Signing happens after, through the chat
    // delegate (`outbox_commit`).
    //
    // Build content based on whether this is a reply or regular
    // message. A private body keeps what it was sealed from, so it
    // can be sealed again if the room's secret rotates while it is
    // being signed (`seal.rs`).
    let reply = reply_ctx.clone();
    // Never below a version this device already sealed a message under
    // here: a failed send sent again waits for that key (`sealing_secret`).
    // A refusal keeps the draft.
    let seal_under = sealing_secret(&current_room, secret)?;
    let content = match (reply_ctx, seal_under) {
        (Some(reply), None) => (
            RoomMessageBody::reply(
                message_text.clone(),
                reply.message_id,
                reply.author_name,
                reply.content_preview,
            ),
            None,
        ),
        (None, None) => (RoomMessageBody::public(message_text.clone()), None),
        (reply, Some((secret, version))) => {
            let seal = match reply {
                Some(reply) => SealInput::Reply {
                    text: message_text.clone(),
                    message_id: reply.message_id,
                    author_name: reply.author_name,
                    content_preview: reply.content_preview,
                },
                None => SealInput::Text(message_text.clone()),
            };
            (seal.seal(&secret, version), Some(seal))
        }
    };

    // Safety net: check encoded content size before signing. Should
    // be unreachable: the input gate measures the same encoded size
    // via RoomMessageBody::measure_* (pinned equal to content_len()
    // by river-core tests). If this fires, the measure helpers have
    // drifted from the body construction above. The send is refused
    // and the composer keeps the draft. Fix the drift, don't relax
    // this check.
    let content_size = content.0.content_len();
    if content_size > max_size {
        error!(
            "BUG: over-size message passed the input gate ({} encoded bytes, max {}) — measure_* drifted from body construction; send refused, draft kept",
            content_size, max_size
        );
        return Err(format!(
            "the message is too long ({content_size} of {max_size} bytes)"
        ));
    }

    let newest = newest_for_send(&current_room, &identity.author_vk, newest, now.into());
    let Some(message) =
        unsigned_message_at(current_room, &identity.author_vk, content, now, newest)
    else {
        return Err("the message could not be encoded".to_string());
    };

    crate::util::debug_log("[send] queued, signing via the delegate");
    // Defer the signal writes to a clean execution context to
    // prevent RefCell re-entrant borrow panics. The caller's `on_outcome`
    // runs in this same defer so `DRAFTS`/`replying_to` are only cleared when
    // `submit_now` actually enqueues the entry; contention keeps the draft.
    crate::util::defer(move || {
        let outcome = match ROOMS.try_peek() {
            Err(_) => {
                warn!("ROOMS signal busy during deferred send; keeping draft");
                Err("the room is busy, try again".to_string())
            }
            Ok(rooms) => {
                let same_identity = rooms
                    .map
                    .get(&current_room)
                    .and_then(|r| r.self_verifying_key())
                    == Some(identity.author_vk);
                drop(rooms);
                if same_identity {
                    outbox_commit::submit_now(
                        current_room,
                        PendingKind::Send {
                            text: message_text,
                            reply,
                        },
                        identity.author_vk,
                        vec![message],
                        identity.fallback_key,
                    );
                    // The conversation goes to the end when the room admits
                    // the message (`outbox_commit::take_own_send_committed`),
                    // not now: nothing of it is in the history yet.
                    #[cfg(target_arch = "wasm32")]
                    request_permission_on_first_message();
                    Ok(())
                } else {
                    Err("this room's identity changed, try again".to_string())
                }
            }
        };
        on_outcome(outcome);
    });
    Ok(())
}

#[component]
pub fn Conversation() -> Element {
    // The open room as the last render whose `ROOMS` read succeeded saw it.
    // See `current_room_data` below.
    let last_good_room = use_hook(|| {
        Rc::new(std::cell::RefCell::new(
            None::<(ed25519_dalek::VerifyingKey, Rc<crate::room_data::RoomData>)>,
        ))
    });
    let current_room_data = {
        let current_room = CURRENT_ROOM.read();
        if let Some(key) = current_room.owner_key {
            // try_read() so a borrowed ROOMS can't panic the render. A
            // contended read renders the open room as last seen, never
            // nothing: with no rows the container collapses, `scrollTop`
            // drops to 0, and nothing puts the reader back when the rows
            // return. Only ever the same room's data (`value_for_room`).
            match ROOMS.try_read() {
                Ok(rooms) => {
                    let fresh = rooms.map.get(&key).cloned().map(Rc::new);
                    *last_good_room.borrow_mut() = fresh.clone().map(|room| (key, room));
                    fresh
                }
                Err(_) => {
                    // This render holds no `ROOMS` subscription; the nudge
                    // renders it again (freenet/river#555).
                    crate::util::signal_guard::anchor();
                    crate::util::signal_guard::schedule_nudge();
                    value_for_room(&last_good_room.borrow(), &key)
                }
            }
        } else {
            None
        }
    };
    // Drives the scroll-to-latest button: "is the newest message's bottom on
    // screen right now?".
    let mut newest_in_view = use_signal(|| true);
    // How many trailing display items the history renders. Grows only when the
    // reader reaches the top of what is rendered — see `INITIAL_WINDOW_ITEMS`.
    let mut window_items = use_signal(|| INITIAL_WINDOW_ITEMS);
    // See `ReaderPosition`.
    let reader_position = use_hook(|| Rc::new(ReaderPosition::default()));
    // After a member-panel toggle has rendered, the column has its new
    // width: put a parked reader back on their row (`after_panel_render`).
    {
        let reader_position = reader_position.clone();
        use_effect(move || {
            // A fallible read with a dependency the nudge can wake, so a
            // contended read cannot leave the effect unsubscribed
            // (dioxus-signal-safety.md, #555).
            crate::util::signal_guard::anchor();
            if MEMBERS_PANEL_OPEN.try_read().is_err() {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
            reader_position.after_panel_render();
        });
    }
    // Whether the opening snap for the CURRENT room has landed. The backfill
    // sentinel only mounts once this is true: a freshly-opened >window room
    // renders at `scrollTop = 0` for a beat before the snap runs, and a
    // sentinel mounted during that beat is intersecting, fires, and cascades
    // the backfill until the whole room is rendered (#501). A signal, not a
    // `Cell`, because the sentinel's `if` in rsx renders from it. Set by
    // `complete_scroll_request`.
    let mut opening_snap_done = use_signal(|| false);

    // Reset the windowing Cells the moment THIS render is for a different
    // room — not only in the effect below, which runs AFTER the first render
    // of the new room has already resolved against the OLD room's anchor and
    // requested size (cloning and patching up to a fully-backfilled room's
    // depth for one wasted frame; #505). Cells are safe to write
    // during render; the signals (`window_items`, `opening_snap_done`) still
    // reset in the effect, so this render substitutes `INITIAL_WINDOW_ITEMS`
    // below and keeps the sentinel unmounted until they catch up.
    // The reaction picker's target and the open reactor list, shared by
    // every message group without being read by them (`reaction_picker.rs`).
    let reaction_surfaces = reaction_picker::use_reaction_surfaces();
    let room_changed_this_render = {
        // `Option<Option<..>>` so the very first render (no room recorded yet)
        // also counts as a change and starts from a clean window.
        let prev_render_room = use_hook(|| {
            Rc::new(std::cell::Cell::new(
                None::<Option<ed25519_dalek::VerifyingKey>>,
            ))
        });
        let room = CURRENT_ROOM.read().owner_key;
        let changed = prev_render_room.get() != Some(room);
        if changed {
            prev_render_room.set(Some(room));
            *reader_position.window_anchor.borrow_mut() = None;
            *reader_position.window_tail.borrow_mut() = None;
            // Never restore the old room's position. `hidden` stays so the
            // reveal still opens the new room.
            *reader_position.anchor.borrow_mut() = None;
            reader_position.has_newer.set(false);
            // The new room opens at its newest message; this also cancels a
            // request made in the old room, and drops the captures taken from
            // the OLD room's geometry, which must not restore into the new
            // room (#505). Unless it opens for a jump to a message, which must
            // not pass through the end: that would read everything below it.
            let for_jump = reply_highlight::PENDING_MESSAGE_JUMP
                .try_peek()
                .is_ok_and(|jump| jump.as_ref().is_some_and(|(to, _)| Some(*to) == room));
            if for_jump {
                reader_position.open_for_jump();
            } else {
                reader_position.request_end(room);
            }
            reader_position.extend_newer.set(false);
            reader_position
                .room_epoch
                .set(reader_position.room_epoch.get().wrapping_add(1));
            // A picker opened in the old room is for nothing here: a pick
            // queued in it now does nothing, and it closes.
            reaction_picker::note_room_shown(room);
            crate::util::defer(move || reaction_surfaces.close_if_stale());
            // The old room's hold and range end with it.
            reader_position.forget_range();
            reader_position.window_rendered.set(0);
            reader_position.window_overgrown.set(false);
        } else {
            // Drop any request made for a room this history no longer shows.
            reader_position.clear_request_if_other_room(room);
        }
        changed
    };

    // The Latest observer, once the effect that installs it has run.
    #[cfg(target_arch = "wasm32")]
    let latest_observer = use_hook(|| {
        Rc::new(std::cell::RefCell::new(
            None::<crate::components::scroll_to_latest::SentinelObserver>,
        ))
    });

    // Re-window when the reader opens a DIFFERENT room. The window means "how
    // far back have I looked in THIS room", so carrying it across rooms would
    // render a freshly-opened room to the depth of the last one.
    //
    // Guarded on an ACTUAL key change: Dioxus re-runs the effect on any write
    // to `CURRENT_ROOM`, and re-selecting the already-open room in the sidebar
    // rewrites it with the same key. Without the guard, that would collapse a
    // window the reader had scrolled back through — dropping them to the newest
    // 60 items mid-read.
    {
        #[cfg(target_arch = "wasm32")]
        let latest_observer = latest_observer.clone();
        let prev_windowed_room =
            use_hook(|| Rc::new(std::cell::Cell::new(None::<ed25519_dalek::VerifyingKey>)));
        use_effect(move || {
            let room = CURRENT_ROOM.read().owner_key;
            // The Cells (anchor, rendered, overgrown) were already reset by
            // the render-side check above; only the SIGNALS reset here,
            // because writing them from render would re-enter the render.
            if prev_windowed_room.get() != room {
                prev_windowed_room.set(room);
                window_items.set(INITIAL_WINDOW_ITEMS);
                // Re-gate the backfill sentinel; see `opening_snap_done`.
                opening_snap_done.set(false);
                // Hide the scroll-to-latest button until the observer reports
                // on the new room, and have it report: otherwise it speaks only
                // on a change, and an end that was out of view and still is
                // would leave the button hidden.
                newest_in_view.set(true);
                #[cfg(target_arch = "wasm32")]
                if let Some(observer) = latest_observer.borrow().as_ref() {
                    observer.report_again();
                }
            }
        });
    }

    // The message being replied to, with the `(room, author)` it is in: only
    // that room and identity's composer shows it or sends with it.
    let mut replying_to: Signal<
        Option<(
            (ed25519_dalek::VerifyingKey, ed25519_dalek::VerifyingKey),
            ReplyContext,
        )>,
    > = use_signal(|| None);
    // Monotonic counter bumped each time a reply is started so `MessageInput`
    // focuses the textarea strictly AFTER Dioxus commits its updated `aria-label`.
    let mut reply_focus_seq: Signal<u64> = use_signal(|| 0);

    // State for delete confirmation modal
    let mut pending_delete: Signal<Option<MessageId>> = use_signal(|| None);

    // Trigger for editing a message from outside MessageGroupComponent (e.g. up-arrow in input)
    // Value is (message_id_str, message_text)
    let mut edit_trigger: Signal<Option<(String, String)>> = use_signal(|| None);

    let current_room_label = use_memo({
        move || {
            // freenet/river#555: anchor before the fallible ROOMS read, so a
            // contended pass cannot strand the room title on a stale value.
            crate::util::signal_guard::anchor();
            let current_room = CURRENT_ROOM.read();
            if let Some(key) = current_room.owner_key {
                let Ok(rooms) = ROOMS.try_read() else {
                    crate::util::signal_guard::schedule_nudge();
                    return "No Room Selected".to_string();
                };
                if let Some(room_data) = rooms.map.get(&key) {
                    return room_data.display_name();
                }
            }
            "No Room Selected".to_string()
        }
    });

    // The current room's own messages that are in the room but have not been
    // sent: a sync pass held them because the room is not subscribed yet. They
    // are marked on the message itself until the change goes out.
    let held_marks = use_memo(move || {
        // freenet/river#555: anchor before the fallible reads.
        crate::util::signal_guard::anchor();
        let none = Rc::new(HeldMarks::default());
        let Some(key) = CURRENT_ROOM.read().owner_key else {
            return none;
        };
        let Ok(sync_info) = SYNC_INFO.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return none;
        };
        // Nothing held (the usual case): do not read, or subscribe to, ROOMS.
        if !sync_info.has_held_update(&key) {
            return none;
        }
        let Ok(rooms) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return none;
        };
        let Some(room_data) = rooms.map.get(&key) else {
            return none;
        };
        let Some(author) = room_data.self_member_id() else {
            return none;
        };
        let (ids, not_sent) = sync_info.held_messages(&key, &room_data.room_state, author);
        Rc::new(HeldMarks { ids, not_sent })
    });

    // Unread activity waiting behind the mobile rooms panel: rooms OTHER
    // than the current one, plus inbound DMs (the DM rail lives in that
    // panel). Drives the badge on the mobile hamburger buttons below so a
    // user deep in one room can tell there are new messages elsewhere.
    // Re-runs when ROOMS mutates (message arrival, read-marker advance) or
    // CURRENT_ROOM changes — both read inside the helper.
    let panel_unread = use_memo(count_unread_behind_rooms_panel);

    // The current room's notification mode, for the header bell icon + tooltip.
    // Absent entry means the default (`MentionsAndReplies`).
    let current_notification_mode = use_memo(move || {
        // freenet/river#555: anchor before the fallible ROOMS read.
        crate::util::signal_guard::anchor();
        let current_room = CURRENT_ROOM.read();
        let Some(key) = current_room.owner_key else {
            return NotificationMode::default();
        };
        match ROOMS.try_read() {
            Ok(rooms) => rooms.notification_mode(&key),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                NotificationMode::default()
            }
        }
    });

    // Memoize room description as rendered HTML (markdown)
    let current_room_description_html = use_memo({
        move || {
            // freenet/river#555: anchor before the fallible ROOMS read.
            crate::util::signal_guard::anchor();
            let current_room = CURRENT_ROOM.read();
            if let Some(key) = current_room.owner_key {
                let Ok(rooms) = ROOMS.try_read() else {
                    crate::util::signal_guard::schedule_nudge();
                    return None;
                };
                if let Some(room_data) = rooms.map.get(&key) {
                    let sealed_desc = room_data
                        .room_state
                        .configuration
                        .configuration
                        .display
                        .description
                        .as_ref()?;
                    let text = unseal_text_or_placeholder(sealed_desc, &room_data.secrets);
                    if text.is_empty() {
                        return None;
                    }
                    return Some(description_to_html(&text, running_behind_freenet_gateway()));
                }
            }
            None
        }
    });

    // Which room's header description is expanded. Compared to the open room
    // in render, and cleared there when the open room changes, so coming back
    // to a room shows its description collapsed again (freenet/river#718).
    let expanded_description_room = use_signal(|| None::<ed25519_dalek::VerifyingKey>);
    // True when the collapsed line does not fit. Stays true while expanded so
    // the chevron does not vanish on the way back to one line.
    let description_overflows = use_signal(|| false);
    // Bumped by every click on the description, every toggle (chevron, text,
    // or a waiting click landing) and every room change. A waiting mouse
    // click toggles only if nothing bumped it meanwhile, so neither a
    // double-click, nor a chevron press, nor a room switch (even A to B and
    // back to A) is followed by a stale toggle.
    let description_toggle_gen = use_hook(|| Rc::new(std::cell::Cell::new(0u64)));
    let description_seen_room =
        use_hook(|| Rc::new(std::cell::Cell::new(None::<ed25519_dalek::VerifyingKey>)));
    let description_pressed_with: PressRecord = use_hook(|| Rc::new(std::cell::RefCell::new(None)));
    {
        let mut description_overflows = description_overflows;
        use_effect(move || {
            crate::util::signal_guard::anchor();
            let Ok(_html) = current_room_description_html.try_read() else {
                crate::util::signal_guard::schedule_nudge();
                return;
            };
            // Read so a collapse remeasures. Do not return early when some
            // OTHER room is the expanded one: that left the flag stuck and
            // the next room showed a chevron on a line that already fit.
            let Ok(_expanded_room) = expanded_description_room.try_read() else {
                crate::util::signal_guard::schedule_nudge();
                return;
            };
            crate::util::defer(move || note_description_overflow(&mut description_overflows));
        });
    }
    // Width changes (rotation, a narrow window, the mobile panel coming back)
    // do not change the description text, so nothing above re-runs. Watch the
    // header column, not the description: the description's own width
    // depends on whether the chevron is showing.
    #[cfg(target_arch = "wasm32")]
    {
        type DescriptionWatch = (
            web_sys::Element,
            web_sys::ResizeObserver,
            wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array)>,
        );
        let description_overflows = description_overflows;
        let watch = use_hook(|| Rc::new(std::cell::RefCell::new(None::<DescriptionWatch>)));
        {
            // The observer and its callback are owned here, not leaked, so a
            // header node change replaces them and an unmount releases them.
            let watch = watch.clone();
            use_drop(move || {
                if let Some((_, observer, _)) = watch.borrow_mut().take() {
                    observer.disconnect();
                }
            });
        }
        use_effect(move || {
            use wasm_bindgen::prelude::*;

            crate::util::signal_guard::anchor();
            let Ok(_html) = current_room_description_html.try_read() else {
                crate::util::signal_guard::schedule_nudge();
                return;
            };
            let Ok(_room) = CURRENT_ROOM.try_read() else {
                crate::util::signal_guard::schedule_nudge();
                return;
            };
            let Some(column) = header_column_element() else {
                return;
            };
            let same = watch
                .borrow()
                .as_ref()
                .is_some_and(|(attached, _, _)| attached == &column);
            if same {
                return;
            }
            if let Some((_, observer, _)) = watch.borrow_mut().take() {
                observer.disconnect();
            }
            let mut description_overflows = description_overflows;
            let cb = Closure::wrap(Box::new(move |_: js_sys::Array| {
                crate::util::defer(move || note_description_overflow(&mut description_overflows));
            }) as Box<dyn FnMut(js_sys::Array)>);
            if let Ok(observer) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
                observer.observe(&column);
                *watch.borrow_mut() = Some((column, observer, cb));
            }
        });
    }

    // Collapse the description when the open room changes. Deferred because
    // this is render; checked again when it runs so a quick switch back does
    // not clear the wrong room.
    if let Ok(open_room) = CURRENT_ROOM.try_read().map(|room| room.owner_key) {
        if description_seen_room.replace(open_room) != open_room {
            description_toggle_gen.set(description_toggle_gen.get().wrapping_add(1));
        }
        let stale = expanded_description_room
            .try_read()
            .is_ok_and(|expanded| expanded.is_some() && *expanded != open_room);
        if stale {
            crate::util::defer(move || {
                let open_room = CURRENT_ROOM.peek().owner_key;
                let stale = expanded_description_room
                    .try_peek()
                    .is_ok_and(|expanded| expanded.is_some() && *expanded != open_room);
                if stale {
                    crate::util::try_set(expanded_description_room, None);
                }
            });
        }
    }

    // Memoize expensive message grouping (decryption + markdown parsing)
    // This prevents re-computing on every render/keystroke
    // Returns a `MessageGroupsValue` (groups, self_member_id, member_names,
    // impersonation checker, deputy badges, owner id) so we can highlight the
    // user's reactions and show names, warnings and badges by the reactors.
    //
    // `last_good_groups` is the memo's last value and the room it was computed
    // for. A contended pass returns it rather than `None`, which would empty
    // the history, for the reason `current_room_data` above keeps the room.
    let last_good_groups = use_hook(|| {
        Rc::new(std::cell::RefCell::new(
            None::<(ed25519_dalek::VerifyingKey, Option<MessageGroupsValue>)>,
        ))
    });
    let message_groups = use_memo(move || {
        // Anchor FIRST: a contended `ROOMS.try_read()` below registers no
        // subscription (dioxus-signals `signal.rs:409` returns before
        // `subscribe`), and a memo clears its dependency set on every pass
        // (dioxus-core `reactive_context.rs:196`). Without the anchor this memo
        // came out of a contended pass subscribed only to CURRENT_ROOM, so it
        // stopped reacting to new messages until the reader switched rooms or
        // reloaded -- while rendering "No messages yet. Start the conversation!"
        // into a room full of history. freenet/river#555.
        crate::util::signal_guard::anchor();
        let key = CURRENT_ROOM.read().owner_key?;
        let Ok(rooms) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            // This room's groups as last computed: another room's never.
            return value_for_room(&last_good_groups.borrow(), &key).flatten();
        };
        let groups = rooms.map.get(&key).and_then(|room_data| {
            let room_state = &room_data.room_state;
            // Check if there are any displayable messages
            if room_state
                .recent_messages
                .display_messages()
                .next()
                .is_some()
            {
                // Only the PUBLIC half is needed here, and only for
                // cosmetics: own-reaction highlighting, `is_self` grouping,
                // deputy badges. `None` (no locally-known identity) is
                // carried through rather than returned: bailing here would
                // render "No messages yet. Start the conversation!" over a
                // room full of history, which is the exact wrong-render
                // freenet/river#555 was about. Nothing is mis-attributed —
                // an unknown identity matches no member.
                let self_member_id: Option<MemberId> = room_data.self_member_id();
                // Build member name lookup (reaction tooltips, @mention chips).
                let member_names: HashMap<MemberId, String> = present_member_infos(room_state)
                    .into_iter()
                    .map(|ami| {
                        (
                            ami.member_info.member_id,
                            display_nickname(
                                &ami.member_info.preferred_nickname,
                                &room_data.secrets,
                            ),
                        )
                    })
                    .collect();
                // Which authors show a 🛡 shield in this viewer's view.
                // Computed once here, not per message: the maps behind it
                // are O(members) to build.
                // The badge map is VIEWER-relative (which deputies could
                // ban *you*), so with no identity there is no viewer to be
                // relative to and the shields degrade to "no badge" — an
                // empty map, exactly what a room with no deputies produces.
                // The helper keeps its `MemberId` parameter: it has ~30
                // call sites, and a fabricated viewer id here would be
                // worse than none.
                let owner_id = MemberId::from(&key);
                let deputy_badges = match self_member_id {
                    Some(self_member_id) => deputy_badges_for_viewer(
                        &room_state.members,
                        &room_state.member_info,
                        &room_data.secrets,
                        owner_id,
                        self_member_id,
                    ),
                    None => HashMap::new(),
                };
                // The ⚠ impersonation checker, from the SAME badge map, so
                // "who is a deputy" has one answer across the conversation
                // and the member list. Built once here, like the badges.
                let impersonation = impersonation_checker_for_viewer(
                    &room_state.member_info,
                    &room_data.secrets,
                    owner_id,
                    &deputy_badges,
                );
                // Borrowed once per pass, not once per message. The old
                // per-message `get_delay_secs` read the same global from
                // inside the loop, so for any room with messages this is
                // the same subscription taken once instead of N times. (A
                // room with no displayable messages never reached that read
                // and so did not subscribe; now it does. Harmless, and
                // noted so the claim is not overstated.)
                // Member-ID tags for colliding names (freenet/river#1213),
                // once per pass like the badges.
                let name_tags = crate::util::name_collision::name_tags_for_room(
                    room_state,
                    &key,
                    &room_data.secrets,
                );
                let receive_times = crate::components::app::receive_times::RECEIVE_TIMES.read();
                let mut groups = group_messages(
                    &room_state.recent_messages,
                    &room_state.member_info,
                    self_member_id,
                    &room_data.secrets,
                    &member_names,
                    &deputy_badges,
                    &impersonation,
                    owner_id,
                    &name_tags,
                    MessageClock {
                        receive_times: &receive_times,
                        // One "now" for the whole pass. Only reached by
                        // messages with no recorded arrival time.
                        fallback_now: Utc::now(),
                    },
                );
                // Who is a newcomer, for every reader (the "new" badge).
                let newcomer_ids: std::collections::HashSet<MemberId> =
                    newcomer_ban::newcomers_of(room_state, &key)
                        .into_iter()
                        .map(|n| n.id)
                        .collect();
                if !newcomer_ids.is_empty() {
                    // Whether the marker is the Sponsor control: one context
                    // per pass, from the shared rule (`newcomer_sponsor`).
                    let sponsor = newcomer_sponsor::SponsorContext::for_room(room_data, &key);
                    for item in groups.iter_mut() {
                        if let DisplayItem::Messages(group) = item {
                            group.is_newcomer = newcomer_ids.contains(&group.author_id);
                            if group.is_newcomer {
                                group.sponsor_mode = sponsor.mode(group.author_id);
                            }
                        }
                    }
                }
                // Which authors the reader may ban as newcomers. One context
                // per pass; a reader who may not ban builds nothing per group.
                if let Some(ctx) = newcomer_ban::ban_context_for(room_data, &key) {
                    for item in groups.iter_mut() {
                        if let DisplayItem::Messages(group) = item {
                            group.can_ban_newcomer = ctx.can_ban(group.author_id);
                        }
                    }
                }
                // The user's own edits, deletes and reactions still being
                // signed show at once (`pending_effects.rs`). A contended
                // read shows the committed state for this pass and nudges.
                let newcomer_eviction = match OUTBOX.try_read() {
                    Ok(outbox) => {
                        if let (Some(self_id), Some(self_vk)) =
                            (self_member_id, room_data.self_verifying_key())
                        {
                            let effects = outbox.pending_effects(&key, &self_vk);
                            apply_pending_effects(&mut groups, &effects, self_id, &member_names);
                        }
                        newcomer_limit::provisional_records(&key, room_data, Some(&outbox))
                            .map(Rc::new)
                    }
                    Err(_) => {
                        crate::util::signal_guard::schedule_nudge();
                        newcomer_limit::provisional_records(&key, room_data, None).map(Rc::new)
                    }
                };
                return Some(Rc::new((
                    groups,
                    self_member_id,
                    member_names,
                    impersonation,
                    deputy_badges,
                    owner_id,
                    name_tags,
                    newcomer_eviction,
                )));
            }
            None
        });
        *last_good_groups.borrow_mut() = Some((key, groups.clone()));
        groups
    });

    // The Latest observer on `bottom-sentinel` (`observe_newest`).
    #[cfg(target_arch = "wasm32")]
    let observer_reader = reader_position.clone();
    #[cfg(target_arch = "wasm32")]
    use_effect(move || {
        let reader_position = observer_reader.clone();
        let observer = observe_newest(&ROOM_HISTORY, newest_in_view, move |intersecting| {
            // The reader scrolled to the newest message, or it came back
            // into view: the read rule may mark it.
            if intersecting {
                note_newest_seen(&reader_position);
            }
        });
        // Kept for the room-change effect above, and disconnected with this
        // component, which a viewed public room replaces.
        *latest_observer.borrow_mut() = observer;
    });

    // The settle listener and the resize observer. Installed once each, in
    // one effect, because they must outlive every re-render of the history,
    // and dropped with this component. Reading `message_groups` only makes the
    // effect re-runnable, so an attempt that found no container yet (nothing
    // rendered) gets another chance.
    #[cfg(target_arch = "wasm32")]
    {
        let reader = reader_position.clone();
        let listening = use_hook(|| Rc::new(std::cell::RefCell::new(None)));
        let observing = use_hook(|| Rc::new(std::cell::RefCell::new(None)));
        {
            // Taken here, not left to the last `Rc`: the effect holds one too.
            let (listening, observing) = (listening.clone(), observing.clone());
            use_drop(move || {
                drop(listening.borrow_mut().take());
                drop(observing.borrow_mut().take());
            });
        }
        use_effect(move || {
            let _retry_on_content_change = message_groups.read().is_some();
            let mut listening = listening.borrow_mut();
            if listening.is_none() {
                *listening = install_scroll_settle_listener(window_items, reader.clone());
            }
            let mut observing = observing.borrow_mut();
            if observing.is_none() {
                *observing = observe_history_resize(reader.clone(), opening_snap_done);
            }
        });
    }

    // After each render that can move rows: a patch behind a hidden panel is
    // noted for the reveal, then the patch corrections, which stand down
    // while a request is pending, then the pending request, then the read
    // rule against what the render left on screen.
    #[cfg(target_arch = "wasm32")]
    {
        let reader_position = reader_position.clone();
        use_effect(move || {
            // Subscribe: a backfill and a newer page change `window_items`,
            // and heads swap on content changes too.
            let has_groups = if let Some((groups, ..)) = message_groups.read().as_deref() {
                reader_position.clear_row_if_missing(groups, CURRENT_ROOM.peek().owner_key);
                true
            } else {
                false
            };
            let _ = window_items();
            // Hook order places the `PENDING_MESSAGE_JUMP` effect after this one, so
            // its `window_items.with_mut` schedules a render + DOM patch before this
            // effect re-runs; any reveal resize afterward sees an expanded DOM.
            reader_position.set_row_needs_render(false);
            note_patch_while_hidden(&reader_position);
            correct_view_after_patch(&reader_position);
            if !complete_scroll_request(&reader_position, opening_snap_done)
                && has_groups
                && reader_position.has_row_request_with_layout()
            {
                // Target item did not mount into a visible, laid-out history;
                // clear the request so following, patch corrections, and trimming
                // do not stay disabled.
                reader_position.clear_request();
            }
            note_newest_seen(&reader_position);
            mention_jump::note_mentions_on_screen(&reader_position);
        });
    }

    // Back in the foreground (the tab became visible, a DM thread closed):
    // whatever is on screen now counts as seen, which nothing else would
    // notice (no scroll, no resize, no observer change). Never scrolls.
    #[cfg(target_arch = "wasm32")]
    {
        let reader_position = reader_position.clone();
        use_effect(move || {
            // Anchored before the fallible reads, this effect's only
            // subscriptions (freenet/river#555).
            crate::util::signal_guard::anchor();
            if crate::components::app::document_title::DOCUMENT_VISIBLE
                .try_read()
                .is_err()
            {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
            if crate::components::direct_messages::OPEN_DM_THREAD
                .try_read()
                .is_err()
            {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
            note_newest_seen(&reader_position);
            mention_jump::note_mentions_on_screen(&reader_position);
        });
    }
    mention_jump::use_mention_tracking(reader_position.clone(), reaction_surfaces);

    // Handler for toggling a reaction on a message (add or remove)
    let handle_toggle_reaction = {
        // Captures NOTHING: this closure is cloned once per rendered row, so a
        // captured RoomData would be a full room-state copy per message. See
        // `current_room_data_snapshot`.
        move |target_message_id: MessageId, emoji: String| {
            let open_room = { CURRENT_ROOM.read().owner_key };
            if let (Some(current_room), Some(current_room_data)) =
                (open_room, current_room_data_snapshot())
            {
                let Some(author_vk) = current_room_data.self_verifying_key() else {
                    warn!("Cannot toggle reaction: no identity for this room");
                    return;
                };

                // Check user's existing reaction on this message (if any)
                // Rule: one reaction per user per message
                let self_member_id = MemberId::from(&author_vk);
                let existing_reaction: Option<String> = current_room_data
                    .room_state
                    .recent_messages
                    .reactions(&target_message_id)
                    .and_then(|reactions| {
                        reactions.iter().find_map(|(e, reactors)| {
                            if reactors.contains(&self_member_id) {
                                Some(e.clone())
                            } else {
                                None
                            }
                        })
                    });
                drop(current_room_data);
                // Count this user's reactions still being signed: the chip on
                // screen already shows them (`pending_effects.rs`), so a second
                // click must undo the pending one, not add it again.
                let pending = match OUTBOX.try_read() {
                    Ok(outbox) => outbox.pending_effects(&current_room, &author_vk),
                    Err(_) => {
                        warn!("Outbox busy while toggling a reaction; using committed reactions");
                        Vec::new()
                    }
                };
                let existing_reaction =
                    own_reaction_after_pending(existing_reaction, &pending, &target_message_id);

                use river_core::room_state::content::ActionContentV1;
                // Build list of actions:
                // - If clicking same emoji: just remove it
                // - If clicking different emoji: remove old (if any) + add new
                let clicked_same = existing_reaction.as_ref() == Some(&emoji);
                let mut actions = Vec::new();
                let mut effects = Vec::new();
                let remove = |emoji: String,
                              actions: &mut Vec<ActionContentV1>,
                              effects: &mut Vec<PendingEffect>| {
                    actions.push(ActionContentV1::remove_reaction(
                        target_message_id.clone(),
                        emoji.clone(),
                    ));
                    effects.push(PendingEffect::Unreact {
                        target: target_message_id.clone(),
                        emoji,
                    });
                };
                if clicked_same {
                    remove(emoji, &mut actions, &mut effects);
                } else {
                    if let Some(old_emoji) = existing_reaction {
                        remove(old_emoji, &mut actions, &mut effects);
                    }
                    actions.push(ActionContentV1::reaction(
                        target_message_id.clone(),
                        emoji.clone(),
                    ));
                    effects.push(PendingEffect::React {
                        target: target_message_id.clone(),
                        emoji,
                    });
                }
                info!("Toggling reaction (clicked_same={})", clicked_same);
                let acted_at = get_current_system_time();
                // Sealed and queued in a clean execution context, under the
                // room's secret as it is then (`submit_action_now`).
                crate::util::defer(move || {
                    report_refused_action(
                        "reaction",
                        submit_action_now(
                            current_room,
                            author_vk,
                            acted_at,
                            "reaction",
                            actions,
                            effects,
                        ),
                    );
                });
            }
        }
    };

    // Handler for deleting a message
    let handle_delete_message = {
        // Captures NOTHING — see `current_room_data_snapshot`.
        move |target_message_id: MessageId| {
            let open_room = { CURRENT_ROOM.read().owner_key };
            if let (Some(current_room), Some(current_room_data)) =
                (open_room, current_room_data_snapshot())
            {
                let Some(author_vk) = current_room_data.self_verifying_key() else {
                    warn!("Cannot delete message: no identity for this room");
                    return;
                };
                drop(current_room_data);

                use river_core::room_state::content::ActionContentV1;
                let effects = vec![PendingEffect::Delete {
                    target: target_message_id.clone(),
                }];
                let actions = vec![ActionContentV1::delete(target_message_id)];
                let acted_at = get_current_system_time();
                // Sealed and queued in a clean execution context, under the
                // room's secret as it is then (`submit_action_now`).
                crate::util::defer(move || {
                    report_refused_action(
                        "delete",
                        submit_action_now(
                            current_room,
                            author_vk,
                            acted_at,
                            "delete",
                            actions,
                            effects,
                        ),
                    );
                });
            }
        }
    };

    // What covers the room for the wait dots (`user_wait_dots.rs`): its
    // delete confirmation and the mobile message sheet.
    let wait_covered_by_delete = pending_delete.read().is_some();
    let wait_covered_by_sheet = reaction_surfaces.mobile_for_render().is_some();

    #[cfg(target_arch = "wasm32")]
    {
        let reader_position = reader_position.clone();
        use_effect(move || {
            crate::util::signal_guard::anchor();
            let target = match reply_highlight::PENDING_MESSAGE_JUMP.try_read() {
                Ok(guard) => guard.clone(),
                Err(_) => {
                    crate::util::signal_guard::schedule_nudge();
                    return;
                }
            };
            let Some((room, anchor_key)) = target else {
                return;
            };
            if CURRENT_ROOM.peek().owner_key != Some(room) {
                if let Ok(mut pending) = reply_highlight::PENDING_MESSAGE_JUMP.signal().try_write()
                {
                    *pending = None;
                } else {
                    crate::util::signal_guard::schedule_nudge();
                }
                return;
            }
            let Ok(groups_guard) = message_groups.try_read() else {
                crate::util::signal_guard::schedule_nudge();
                return;
            };
            let Some((groups, ..)) = groups_guard.as_deref() else {
                // Keep PENDING_MESSAGE_JUMP until message_groups loads.
                return;
            };
            let idx = groups
                .iter()
                .position(|item| history_scroll::item_holds_anchor_key(item, &anchor_key));
            let mut pending_sig = reply_highlight::PENDING_MESSAGE_JUMP.signal();
            let Ok(mut pending) = pending_sig.try_write() else {
                crate::util::signal_guard::schedule_nudge();
                return;
            };
            *pending = None;
            drop(pending);
            let opening = reader_position.take_opening_jump();
            let Some(idx) = idx else {
                drop(groups_guard);
                if opening {
                    reader_position.request_end(Some(room));
                    complete_scroll_request(&reader_position, opening_snap_done);
                }
                crate::util::defer(|| {
                    crate::components::toast::show_toast(
                        "Could not find that message in the room.",
                        None,
                    )
                });
                return;
            };
            let needed = groups.len().saturating_sub(idx);
            drop(groups_guard);
            reader_position.request_row(room, anchor_key);
            // Try completing against already-mounted rows first when already on the
            // latest range; if newer items are held back (`has_newer`), or the target
            // is not mounted / history is hidden behind Members/Discover, dirty
            // `window_items` to release the held range and run post-render completion.
            let landed = !reader_position.hidden()
                && !reader_position.has_newer.get()
                && complete_scroll_request(&reader_position, opening_snap_done);
            if landed {
                mention_jump::note_mentions_on_screen(&reader_position);
            } else {
                // `with_mut` intentionally marks `window_items` dirty even when `*n >= needed`
                // so the render drops any held range and schedules the post-render
                // completion effect above.
                reader_position.set_row_needs_render(true);
                window_items.with_mut(|n| *n = (*n).max(needed));
            }
        });
    }

    // The message groups' handlers, created once. An `EventHandler` compares
    // by pointer, so a closure written in the row loop is a new handler on
    // every render: no group's props ever compared equal, and every group
    // re-rendered whenever the conversation did, three or four times on
    // opening a room. `use_callback` keeps one `Callback` and replaces its
    // body each render, so a group whose data is unchanged is skipped.
    let on_group_react = use_callback(move |(msg_id, emoji): (MessageId, String)| {
        handle_toggle_reaction(msg_id, emoji);
    });
    let on_group_request_delete = use_callback(move |msg_id: MessageId| {
        pending_delete.set(Some(msg_id));
    });
    // Called from the edit form's deferred save, which keeps the form open
    // with the reason when the edit is refused (`save_edit_now`).
    let on_group_edit = use_callback(
        move |(room, msg_id, new_text): (ed25519_dalek::VerifyingKey, MessageId, String)| {
            edit_message_now(room, msg_id, new_text)
        },
    );
    let on_group_reply = use_callback(
        move |(room, ctx): (ed25519_dalek::VerifyingKey, ReplyContext)| {
            if CURRENT_ROOM.peek().owner_key != Some(room) {
                return;
            }
            let Some(author) = ROOMS
                .try_peek()
                .ok()
                .and_then(|rooms| rooms.map.get(&room).and_then(|r| r.self_verifying_key()))
            else {
                return;
            };
            if message_input::is_send_active(&room, &author) {
                return;
            }
            replying_to.set(Some(((room, author), ctx)));
            let next = reply_focus_seq.peek().wrapping_add(1);
            reply_focus_seq.set(next);
        },
    );
    // The mobile message sheet's actions (`mobile_message_sheet.rs`), run
    // after the sheet has closed. Checked here against the messages as they
    // are now, not as the sheet opened on them: the row must still hold that
    // message, and Edit and Delete must still be on your own. Each then goes
    // the way the footer's control does.
    let on_mobile_action = use_callback(
        move |(action, row, message): (MobileAction, String, MessageId)| {
            let groups = message_groups.peek();
            let Some((items, _, member_names, _, _, _, _, _)) = groups.as_deref() else {
                return;
            };
            let Some((group, msg)) = items.iter().find_map(|item| match item {
                DisplayItem::Messages(group) => group
                    .messages
                    .iter()
                    .find(|m| m.id == row && m.message_id == message)
                    .map(|m| (group, m)),
                DisplayItem::Event(_) => None,
            }) else {
                return;
            };
            match action {
                MobileAction::Reply => {
                    if let Some(room) = CURRENT_ROOM.peek().owner_key {
                        on_group_reply.call((
                            room,
                            ReplyContext {
                                message_id: msg.message_id.clone(),
                                author_name: group.author_name.clone(),
                                author_tag: group.author_tag.clone(),
                                content_preview: reply_preview(&msg.content_text, member_names),
                            },
                        ));
                    }
                }
                MobileAction::Edit if group.is_self => {
                    edit_trigger.set(Some((msg.id.clone(), msg.content_text.clone())));
                }
                MobileAction::Delete if group.is_self => {
                    on_group_request_delete.call(msg.message_id.clone());
                }
                MobileAction::BanNewcomer if group.can_ban_newcomer => {
                    if let Some(room) = CURRENT_ROOM.peek().owner_key {
                        // Tagged, so two newcomers sharing a name are told apart (#1213).
                        newcomer_ban::request_ban(
                            room,
                            group.author_id,
                            tagged(&group.author_name, group.author_tag.as_deref()),
                        );
                    }
                }
                MobileAction::Edit | MobileAction::Delete | MobileAction::BanNewcomer => {}
            }
        },
    );

    let on_close_delete_modal = use_callback(move |_| {
        pending_delete.set(None);
    });

    rsx! {
        div { class: "flex-1 flex flex-col min-w-0 bg-panel",
            // Room header
            {
                current_room_data.as_ref().map(|header_room| {
                    let open_room_details = move || {
                        crate::util::defer(move || {
                            if let Some(current_room) = CURRENT_ROOM.read().owner_key {
                                EDIT_ROOM_MODAL.with_mut(|modal| {
                                    modal.room = Some(current_room);
                                });
                            }
                        });
                    };
                    let room_key = CURRENT_ROOM.read().owner_key;
                    // Members in the room: the owner plus every member record,
                    // the same set the member panel lists.
                    let member_count = header_room.room_state.members.members.len() + 1;
                    // Newcomers one tap would sponsor, for the phone's Members
                    // button. Zero for a reader who cannot sponsor.
                    let newcomers_waiting = room_key
                        .map(|k| newcomer_sponsor::SponsorContext::for_room(header_room, &k).waiting())
                        .unwrap_or(0);
                    let phone_members_label = match newcomers_waiting {
                        0 => format!("Members, {member_count}"),
                        1 => format!("Members, {member_count}, 1 newcomer waiting for a sponsor"),
                        n => format!("Members, {member_count}, {n} newcomers waiting for a sponsor"),
                    };
                    // What is shown: the stored choice, else automatic by width.
                    let members_open = crate::components::app::members_panel_shown(
                        *MEMBERS_PANEL_OPEN.read(),
                        *crate::components::app::WIDE_VIEWPORT.read(),
                    );
                    let description_expanded = expanded_description_room.read().as_ref()
                        == room_key.as_ref()
                        && room_key.is_some();
                    let description_can_toggle =
                        description_expanded || *description_overflows.read();
                    let toggle_description = {
                        let toggle_gen = description_toggle_gen.clone();
                        move || {
                            toggle_gen.set(toggle_gen.get().wrapping_add(1));
                            crate::util::defer(move || {
                                // A delayed description click can land after
                                // a room switch; it belongs to the old room.
                                if CURRENT_ROOM.peek().owner_key != room_key {
                                    return;
                                }
                                let Ok(open) = expanded_description_room
                                    .try_peek()
                                    .map(|expanded| expanded.as_ref() == room_key.as_ref())
                                else {
                                    return;
                                };
                                crate::util::try_set(expanded_description_room, if open { None } else { room_key });
                            });
                        }
                    };
                    rsx! {
                        // Full width, left-aligned like the rows below it: no
                        // centred column leaving a void either side.
                        div { class: "flex-shrink-0 px-3 md:pl-5 md:pr-3 py-3 border-b border-border bg-panel",
                            div {
                                "data-testid": "room-header-row",
                                class: "flex items-center justify-between gap-2 md:gap-3",
                                // Mobile: hamburger to open rooms panel. `mr-1` plus the row
                                // `gap-2` keep this switch-rooms button clear of the room-name
                                // tap target so a touch user does not open the room-details
                                // modal by mistake when reaching for the room list (#402).
                                button {
                                    // `relative` anchors the unread badge overlay.
                                    class: "relative md:hidden flex-shrink-0 mr-1 p-2 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                                    "data-testid": "hamburger-rooms-button",
                                    // The button's aria-label overrides descendant text in
                                    // accessible-name computation, so the unread count must
                                    // live HERE — the badge below is visual-only.
                                    "aria-label": if panel_unread().count > 0 {
                                        format!("Open room list, {} unread", panel_unread().count)
                                    } else {
                                        "Open room list".to_string()
                                    },
                                    onclick: {
                                        let reader_position = reader_position.clone();
                                        move |_| {
                                            remember_reading_position(&reader_position);
                                            crate::util::defer(move || *MOBILE_VIEW.write() = MobileView::Rooms)
                                        }
                                    },
                                    {line_icon(MENU_ICON_PATH, 20)}
                                    // Unread-elsewhere badge: new messages in OTHER rooms
                                    // (and DMs) are invisible on mobile while a room fills
                                    // the screen — surface them on the room-list button.
                                    CountBadge { count: panel_unread().count, quiet: !panel_unread().alerts, position: "top-0 right-0", testid: "hamburger-unread-badge" }
                                }
                                crate::components::mentions_inbox::MentionsInboxButton {
                                    testid: "header-mentions-button",
                                    class: "md:hidden",
                                }
                                // Description is a sibling of the title button, not a child:
                                // `<a>` is interactive content and cannot be nested inside
                                // `<button>` per the HTML spec. Nesting also bubbles link
                                // clicks to the modal-opening onclick handler.
                                div { id: "room-header-column", class: "min-w-0 flex-1",
                                    // Title on the left; `ml-auto` on the (i) pushes (i)
                                    // and the bell to the right edge.
                                    div { class: "flex items-center gap-1 min-w-0",
                                        button {
                                            // `md:-ml-3` pulls only the LEFT hover edge outward on
                                            // desktop (no adjacent hamburger there). On mobile
                                            // the negative margin is dropped so this room-details
                                            // target stays clear of the hamburger (#402).
                                            class: "flex items-center px-3 py-0.5 md:-ml-3 rounded-lg bg-transparent hover:bg-surface transition-colors cursor-pointer min-w-0",
                                            // The whole name on hover: the heading below stops at
                                            // two lines (freenet/river#1243). Room details is the
                                            // (i) button's tooltip too.
                                            title: "{current_room_label} (room details)",
                                            "data-testid": "room-title-button",
                                            onclick: move |_| open_room_details(),
                                            h2 { class: "text-[16px] leading-6 font-semibold text-text text-start line-clamp-2 break-words",
                                                "{current_room_label}"
                                            }
                                        }
                                    }
                                    if let Some(desc_html) = current_room_description_html.read().as_ref() {
                                        div { class: "flex items-start gap-1 min-w-0",
                                            div {
                                                id: "room-header-description",
                                                "data-testid": "room-header-description",
                                                "data-expanded": if description_expanded { "true" } else { "false" },
                                                class: room_description_class(
                                                    description_expanded,
                                                    description_can_toggle,
                                                ),
                                                onpointerdown: {
                                                    let pressed = description_pressed_with.clone();
                                                    move |e: PointerEvent| {
                                                        record_press(&pressed, e.data().pointer_type());
                                                    }
                                                },
                                                onpointercancel: {
                                                    let pressed = description_pressed_with.clone();
                                                    move |_| {
                                                        pressed.borrow_mut().take();
                                                    }
                                                },
                                                onclick: {
                                                    let toggle_description = toggle_description.clone();
                                                    let toggle_gen = description_toggle_gen.clone();
                                                    let pressed = description_pressed_with.clone();
                                                    move |evt| {
                                                        // Every click, the second of a
                                                        // double-click included, cancels a
                                                        // toggle still waiting below.
                                                        let armed = toggle_gen.get().wrapping_add(1);
                                                        toggle_gen.set(armed);
                                                        let pressed_with = take_fresh_press(&pressed);
                                                        if description_click_is_link(&evt)
                                                            || description_click_is_multi(&evt)
                                                            || !description_selection_is_collapsed()
                                                            || !*description_overflows.peek()
                                                                && !description_expanded
                                                        {
                                                            return;
                                                        }
                                                        // A finger toggles at once: a double tap
                                                        // does not select a word. A pen waits like
                                                        // a mouse, since a pen double-tap selects a
                                                        // word in desktop browsers.
                                                        if pressed_with.as_deref() == Some("touch") {
                                                            toggle_description();
                                                            return;
                                                        }
                                                        // The first click of a double-click has
                                                        // detail 1, so it cannot be told apart
                                                        // here. Wait out the double-click window:
                                                        // toggling now would reflow the text under
                                                        // the pointer, and the second click would
                                                        // select a different word or none.
                                                        let toggle_gen = toggle_gen.clone();
                                                        let toggle_description = toggle_description.clone();
                                                        let wait_ms = description_click_wait_ms();
                                                        mark_description_click(armed, None);
                                                        crate::util::safe_spawn_local(async move {
                                                            crate::util::sleep(crate::util::millis(wait_ms)).await;
                                                            let toggles = toggle_gen.get() == armed
                                                                && description_selection_is_collapsed();
                                                            mark_description_click(
                                                                armed,
                                                                Some(if toggles { "toggled" } else { "cancelled" }),
                                                            );
                                                            if toggles {
                                                                toggle_description();
                                                            }
                                                        });
                                                    }
                                                },
                                                dangerous_inner_html: "{desc_html}"
                                            }
                                            if description_can_toggle {
                                                button {
                                                    "data-testid": "room-description-toggle",
                                                    // 24px square (WCAG 2.2 target size) around a
                                                    // 14px icon. The negative margin keeps its
                                                    // layout height at 12px, under the 16px line,
                                                    // so the header does not grow.
                                                    class: "flex-shrink-0 inline-flex items-center justify-center w-6 h-6 -my-1.5 rounded-lg text-text-muted hover:text-accent hover:bg-surface transition-colors",
                                                    "aria-expanded": if description_expanded { "true" } else { "false" },
                                                    "aria-label": if description_expanded { "Hide room description" } else { "Show room description" },
                                                    title: if description_expanded { "Hide room description" } else { "Show room description" },
                                                    onclick: {
                                                        let toggle_description = toggle_description.clone();
                                                        move |_| toggle_description()
                                                    },
                                                    if description_expanded {
                                                        {line_icon(CHEVRON_UP_ICON_PATH, 14)}
                                                    } else {
                                                        {line_icon(CHEVRON_DOWN_ICON_PATH, 14)}
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                // The room's actions, right-aligned: details, notifications,
                                // and the members button (a toggle on desktop, the
                                // Members view on a phone).
                                div { class: "flex items-center gap-1 flex-shrink-0",
                                        button {
                                            "data-testid": "message-history-button",
                                            class: "flex-shrink-0 p-1.5 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                                            title: "Search and older messages",
                                            "aria-label": "Search and older messages",
                                            "aria-haspopup": "dialog",
                                            onclick: move |_| crate::components::message_history_view::open_current(),
                                            {line_icon(SEARCH_ICON_PATH, 19)}
                                        }
                                        button {
                                            "data-testid": "room-info-button",
                                            class: "flex-shrink-0 p-1.5 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                                            title: "Room details",
                                            "aria-label": "Room details",
                                            onclick: move |_| open_room_details(),
                                            {line_icon(INFO_ICON_PATH, 19)}
                                        }
                                        // Per-room notification preference. Icon reflects state:
                                        // bell = notifying, bell-slash = muted; the tooltip names
                                        // the exact mode. Opens the compact NotificationModal.
                                        // Sized to 16px to pair with the adjacent (i) icon.
                                        {
                                            let mode = *current_notification_mode.read();
                                            let mode_title = match mode {
                                                NotificationMode::All => "Notifications: All messages",
                                                NotificationMode::MentionsAndReplies => "Notifications: Mentions & replies only",
                                                NotificationMode::Muted => "Notifications: Muted",
                                            };
                                            // The browser may be refusing to deliver, which makes
                                            // every mode above inert (freenet/river#510).
                                            let blocked = crate::components::app::notifications::delivery_is_blocked(
                                                mode,
                                                crate::components::app::notifications::current_notification_status(),
                                            );
                                            rsx! {
                                        button {
                                            "data-testid": "notification-bell-button",
                                            class: "relative flex-shrink-0 p-1.5 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                                            // `title` stays the MODE alone. The blocked state rides
                                            // on `aria-label` and the dot instead, so the tooltip
                                            // keeps naming exactly one thing.
                                            title: mode_title,
                                            "aria-label": if blocked {
                                                format!("{mode_title} (your browser is not delivering notifications)")
                                            } else {
                                                mode_title.to_string()
                                            },
                                            onclick: move |_| {
                                                crate::util::defer(move || {
                                                    if let Some(current_room) = CURRENT_ROOM.read().owner_key {
                                                        NOTIFICATION_MODAL.with_mut(|modal| {
                                                            modal.room = Some(current_room);
                                                        });
                                                    }
                                                });
                                            },
                                            if mode == NotificationMode::Muted {
                                                {line_icon(BELL_OFF_ICON_PATH, 19)}
                                            } else {
                                                {line_icon(BELL_ICON_PATH, 19)}
                                            }
                                            if blocked {
                                                // Decorative: `aria-hidden` keeps it out of the
                                                // button's accessible name, which the `aria-label`
                                                // above already carries in full. A badge that
                                                // announced itself separately would append to the
                                                // button's name instead of replacing it.
                                                span {
                                                    "data-testid": "notification-blocked-badge",
                                                    "aria-hidden": "true",
                                                    // `ring-panel` needs the hand-written
                                                    // `@utility` in tailwind.css: `--color-panel` is
                                                    // declared on `:root`, outside `@theme`, so
                                                    // Tailwind v4 generates no colour utility for it
                                                    // and `ring-1` would fall back to `currentColor`
                                                    // — a grey ring that turns blue on hover.
                                                    class: "absolute top-0.5 right-0.5 h-2 w-2 rounded-full bg-error ring-1 ring-panel",
                                                }
                                            }
                                        }
                                            }
                                        }
                                    // 768px and wider: show or hide the member panel, for
                                    // this session (`MEMBERS_PANEL_OPEN`, no localStorage):
                                    // the opposite of what is shown now, held at any width.
                                    button {
                                        "data-testid": "members-panel-toggle",
                                        class: "hidden md:inline-flex items-center gap-1 h-8 px-2 rounded-lg text-text-muted hover:text-text hover:bg-surface aria-pressed:bg-surface aria-pressed:text-text transition-colors flex-shrink-0",
                                        title: if members_open { "Hide members" } else { "Show members" },
                                        "aria-label": "Members, {member_count}",
                                        "aria-pressed": if members_open { "true" } else { "false" },
                                        "aria-controls": "members-rail",
                                        onclick: {
                                            let reader_position = reader_position.clone();
                                            move |_| {
                                                // The chat column changes width and every row
                                                // rewraps: keep the reader on their row.
                                                reader_position.capture_before_reflow();
                                                let reader_position = reader_position.clone();
                                                crate::util::defer(move || {
                                                    reader_position.note_panel_toggle_written();
                                                    let shown = crate::components::app::members_panel_shown(
                                                        *MEMBERS_PANEL_OPEN.peek(),
                                                        *crate::components::app::WIDE_VIEWPORT.peek(),
                                                    );
                                                    *MEMBERS_PANEL_OPEN.write() = Some(!shown);
                                                });
                                            }
                                        },
                                        {line_icon(PEOPLE_ICON_PATH, 19)}
                                        span { class: "text-[12.5px] font-bold tabular-nums", "{member_count}" }
                                    }
                                    // Phone: open the Members view.
                                    button {
                                        "data-testid": "header-members-button",
                                        class: "md:hidden inline-flex items-center gap-1 h-9 px-2 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors flex-shrink-0",
                                        title: "Members",
                                        "aria-label": "{phone_members_label}",
                                        onclick: {
                                            let reader_position = reader_position.clone();
                                            move |_| {
                                                remember_reading_position(&reader_position);
                                                crate::util::defer(move || *MOBILE_VIEW.write() = MobileView::Members)
                                            }
                                        },
                                        {line_icon(PEOPLE_ICON_PATH, 19)}
                                        span { class: "text-[12.5px] font-bold tabular-nums", "{member_count}" }
                                        if newcomers_waiting > 0 {
                                            // Newcomers waiting for a sponsor (#1222):
                                            // the panel's prompt is a tap away.
                                            span {
                                                "data-testid": "header-newcomers-badge",
                                                "aria-hidden": "true",
                                                class: "ml-0.5 px-1 rounded border border-[var(--color-link)] text-[var(--color-link)] text-[10.5px] font-bold uppercase leading-4",
                                                "{newcomers_waiting} new"
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                })
            }

            // Launch gate 2: owner notice for an open room under pressure.
            OwnerNewcomerNotice {}

            // Message area with constrained width
            // Outer div handles flex sizing; inner div handles scrolling.
            // Combining flex-1 with overflow on the same element causes the
            // scroll container to shift behind the sidebar during re-renders.
            // With no room, `hidden` gives the panel to the no-room footer
            // below; the history stays mounted for the next room's opening.
            div {
                class: if current_room_data.is_some() { "flex-1 min-h-0 relative" } else { "hidden" },
                div {
                    // `overflow-x-hidden` is a backstop: the popovers open toward
                    // the roomier side, so at most a few px can pass the edge;
                    // clip that rather than show a horizontal scrollbar. #402.
                    class: "h-full overflow-y-auto overflow-x-hidden",
                    // `overflow-anchor: none`: our own corrections (the
                    // backfill restore, the head reposition, the reveal restore)
                    // own this container's `scrollTop`. Safari before 27 has no
                    // scroll anchoring, so relying on the browser would jump
                    // every older-history page there by the height it adds, and
                    // two owners of one job would fight. Inline style, not a
                    // Tailwind arbitrary class, so it cannot depend on the class
                    // scanner seeing it.
                    style: "overflow-anchor:none;",
                    id: "chat-scroll-container",
                    "data-testid": "chat-scroll-container",
                    // Rows and their hover band span the conversation column,
                    // which is centred on a wide window (`.conversation-column`);
                    // the body text keeps its own 76ch measure.
                    div { class: "py-4 conversation-column", id: "chat-content",
                    {
                        // Use memoized message groups to avoid expensive re-computation on keystrokes
                        if current_room_data.is_some() {
                            match message_groups.read().as_deref() {
                                Some((
                                    groups,
                                    self_member_id,
                                    member_names,
                                    impersonation,
                                    deputy_badges,
                                    owner_id,
                                    name_tags,
                                    newcomer_eviction,
                                )) => {
                                    // Render only the tail the reader has asked
                                    // for. Slicing BEFORE the clone is the
                                    // point: `GroupedMessage` carries the
                                    // rendered HTML of every message it holds,
                                    // so cloning the whole history here — on
                                    // every re-render — would pay most of the
                                    // cost the window exists to avoid.
                                    // Subscribe every render; the value is
                                    // substituted on a room switch because the
                                    // signal's own reset only lands in the
                                    // NEXT render's effect pass.
                                    let subscribed_window = window_items();
                                    let requested_window = if room_changed_this_render {
                                        INITIAL_WINDOW_ITEMS
                                    } else {
                                        subscribed_window
                                    };
                                    // An own send the room just admitted goes
                                    // to the end, like a followed arrival, in
                                    // the render that shows it, and only in
                                    // the room it was sent to.
                                    if outbox_commit::take_own_send_committed(CURRENT_ROOM.peek().owner_key) {
                                        reader_position.request_end(CURRENT_ROOM.peek().owner_key);
                                    }
                                    #[cfg(target_arch = "wasm32")]
                                    reader_position.clear_row_if_missing(
                                        groups,
                                        CURRENT_ROOM.peek().owner_key,
                                    );
                                    #[cfg(target_arch = "wasm32")]
                                    let requested_window = requested_window.max(
                                        reader_position.min_window_for_pending_row(
                                            groups,
                                            CURRENT_ROOM.peek().owner_key,
                                        ),
                                    );
                                    // Before the range resolves, so a follow
                                    // selects the latest range in this render.
                                    #[cfg(target_arch = "wasm32")]
                                    follow_arrival_at_end(
                                        groups,
                                        CURRENT_ROOM.peek().owner_key,
                                        &reader_position,
                                    );
                                    let (history_window, head_removed) = resolve_rendered_range(
                                        groups,
                                        requested_window,
                                        CURRENT_ROOM.peek().owner_key,
                                        &reader_position,
                                    );
                                    // A request about to move the view anyway
                                    // needs no compensation.
                                    if head_removed && !reader_position.has_request() {
                                        // The DOM still shows the previous
                                        // render here.
                                        #[cfg(target_arch = "wasm32")]
                                        reader_position.capture_before_patch();
                                    }
                                    let withheld_newer = groups.len() - history_window.end;
                                    let room_is_full = current_room_data.as_ref().is_some_and(|rd| {
                                        let state = &rd.room_state;
                                        state.recent_messages.messages.iter()
                                            .filter(|m| !m.message.content.is_event())
                                            .count()
                                            >= state.configuration.configuration.max_recent_messages
                                    });
                                    let groups =
                                        groups[history_window.start..history_window.end].to_vec();
                                    let self_member_id = *self_member_id;
                                    let owner_id = *owner_id;
                                    // One copy shared by every group, which clone the pointer.
                                    let member_names = Rc::new(member_names.clone());
                                    let impersonation = impersonation.clone();
                                    let deputy_badges = deputy_badges.clone();
                                    let name_tags = name_tags.clone();
                                    // This viewer's avatar hue for each author in the
                                    // rendered range, under the room's salt. No salt
                                    // (the viewer's seed not read yet, or unreadable)
                                    // leaves every avatar neutral; there is
                                    // deliberately no other source (`avatar_salt.rs`).
                                    let author_hues: HashMap<MemberId, u16> = {
                                        let owner_vk = CURRENT_ROOM.peek().owner_key;
                                        let salt = owner_vk.and_then(|vk| {
                                            crate::avatar_salt::ensure_avatar_salt(vk.to_bytes());
                                            // A contended read anchors and nudges, so
                                            // the nudge renders this again (#555).
                                            crate::avatar_salt::salt_for_render(&vk.to_bytes())
                                        });
                                        match (salt, owner_vk, current_room_data.as_ref()) {
                                            (Some(salt), Some(owner_vk), Some(rd)) => groups
                                                .iter()
                                                .filter_map(|item| match item {
                                                    DisplayItem::Messages(g) => Some(g.author_id),
                                                    DisplayItem::Event(_) => None,
                                                })
                                                .collect::<HashSet<MemberId>>()
                                                .into_iter()
                                                .filter_map(|author| {
                                                    avatar::member_vk_bytes(&rd.room_state, &owner_vk, author)
                                                        .map(|vk| (author, avatar::display_hue(&salt, &vk)))
                                                })
                                                .collect(),
                                            _ => HashMap::new(),
                                        }
                                    };
                                    // Room limits for the in-place edit form's
                                    // encoded-size gate (same measure the
                                    // contract enforces on the edit action).
                                    let (edit_max_size, edit_is_private) = current_room_data
                                        .as_ref()
                                        .map(|rd| {
                                            (
                                                rd.room_state
                                                    .configuration
                                                    .configuration
                                                    .max_message_size,
                                                rd.is_private(),
                                            )
                                        })
                                        .unwrap_or((usize::MAX, false));
                                    // Flatten the message/event groups into render rows,
                                    // inserting a day-change separator row above the first
                                    // item of each local calendar day (a run of messages on
                                    // the same day shows a single "Today" / "Monday, June 3"
                                    // divider). Each row renders as a single keyed root so the
                                    // list keeps diffing by key — see DisplayRow. The separator
                                    // labels are computed at render time so relative
                                    // "Today"/"Yesterday" labels stay fresh across re-renders.
                                    let rows: Vec<DisplayRow> = {
                                        let item_dates: Vec<chrono::NaiveDate> = groups
                                            .iter()
                                            .map(|item| {
                                                local_message_date(display_item_time_ms(item))
                                            })
                                            .collect();
                                        let labels =
                                            date_separator_labels(&item_dates, local_today());
                                        let mut rows = Vec::with_capacity(groups.len());
                                        for (item, label) in groups.into_iter().zip(labels) {
                                            if let Some(label) = label {
                                                rows.push(DisplayRow::DateSeparator {
                                                    key: format!("date-sep-{}", display_item_key(&item)),
                                                    label,
                                                });
                                            }
                                            rows.push(DisplayRow::Item(item));
                                        }
                                        rows
                                    };
                                    Some(rsx! {
                                        // Backfill trigger while older items
                                        // are held back; see `BACKFILL_LEAD_PX`.
                                        // Outside the history list, so it
                                        // adds no row of its own to the
                                        // history. Waits for the opening snap
                                        // (see `opening_snap_done`) and for
                                        // that signal's room-change reset.
                                        if history_window.has_older
                                            && opening_snap_done()
                                            && !room_changed_this_render
                                        {
                                            // Zero-height wrapper: the strip
                                            // inside adds no layout.
                                            div { style: "position:relative;height:0;",
                                                div {
                                                    id: "top-backfill-sentinel",
                                                    // Inline style: the class
                                                    // scanner does not see class
                                                    // names built inside rsx.
                                                    style: "position:absolute;top:0;height:{BACKFILL_LEAD_PX}px;width:1px;",
                                                    onvisible: {
                                                        let reader_position = reader_position.clone();
                                                        move |evt: dioxus::prelude::Event<VisibleData>| {
                                                            if evt.data().is_intersecting().unwrap_or(false) {
                                                                // Before the re-render; see
                                                                // `restore_after_patch`.
                                                                #[cfg(target_arch = "wasm32")]
                                                                reader_position.capture_before_patch();
                                                                // See `grown_window`.
                                                                window_items.with_mut(|n| {
                                                                    *n = grown_window(*n, reader_position.window_rendered.get())
                                                                });
                                                            }
                                                        }
                                                    },
                                                }
                                            }
                                        }
                                        // The room drops its oldest messages once it
                                        // is full: the rest are in the saved history.
                                        if room_is_full && !history_window.has_older {
                                            div { class: "flex justify-center pb-3",
                                                button {
                                                    r#type: "button",
                                                    "data-testid": "older-messages-button",
                                                    class: "px-3 py-1.5 rounded-lg text-[13px] text-link hover:bg-surface transition-colors",
                                                    "aria-haspopup": "dialog",
                                                    onclick: move |_| crate::components::message_history_view::open_current(),
                                                    "Older messages"
                                                }
                                            }
                                        }
                                        div {
                                            // `.msg-history` (main.css) spaces the items and
                                            // cancels the newest row's bottom padding.
                                            class: "msg-history",
                                            // Stable automation hook for the
                                            // history rows (AGENTS.md test-id
                                            // rule); additive markup only.
                                            "data-testid": "conversation-history",
                                            // Newer items withheld below the
                                            // reader, for tests (additive markup).
                                            "data-newer-withheld": "{withheld_newer}",
                                            {rows.into_iter().map({
                                                let member_names = member_names.clone();
                                                let impersonation = impersonation.clone();
                                                let deputy_badges = deputy_badges.clone();
                                                let name_tags = name_tags.clone();
                                                let author_hues = author_hues.clone();
                                                move |row| {
                                                let member_names = member_names.clone();
                                                let impersonation = impersonation.clone();
                                                let deputy_badges = deputy_badges.clone();
                                                let name_tags = name_tags.clone();
                                                match row {
                                                    DisplayRow::DateSeparator { key, label } => rsx! {
                                                        // A hairline with the label (`.msg-day`).
                                                        div {
                                                            key: "{key}",
                                                            "data-testid": "date-separator",
                                                            class: "msg-day",
                                                            "{label}"
                                                        }
                                                    },
                                                    DisplayRow::Item(DisplayItem::Event(summary)) => {
                                                        let (names, rest) = event_summary_parts(&summary.names);
                                                        let time = format_utc_as_local_time(summary.last_time.timestamp_millis());
                                                        let key = summary.id.clone();
                                                        rsx! {
                                                            div {
                                                                key: "{key}",
                                                                "data-item-key": "{key}",
                                                                // For `capture_reading_anchor`.
                                                                "data-anchor-key": "{key}",
                                                                "data-testid": "join-notice",
                                                                class: "msg-event",
                                                                span { class: "msg-gutter", {line_icon(JOIN_ICON_PATH, 14)} }
                                                                span { class: "min-w-0 [overflow-wrap:anywhere]",
                                                                    if names.is_empty() {
                                                                        // "N people joined" names them on
                                                                        // hover (`title`) and on a tap or
                                                                        // click, which opens the list
                                                                        // below. A native `details` keeps
                                                                        // the open state in the DOM, so a
                                                                        // re-render does not close it.
                                                                        details { class: "join-names",
                                                                            summary {
                                                                                "data-testid": "join-notice-toggle",
                                                                                title: "{join_names_list(&summary.names)}",
                                                                                span { class: "join-names-count", "{rest}" }
                                                                                " · {time}"
                                                                            }
                                                                            // One span per name, the separators
                                                                            // muted, so a nickname holding ", "
                                                                            // does not read as two people.
                                                                            div {
                                                                                "data-testid": "join-notice-names",
                                                                                class: "join-names-list",
                                                                                for (i, name) in summary.names.iter().enumerate() {
                                                                                    if i > 0 { ", " }
                                                                                    span { class: "join-name", "{name}" }
                                                                                }
                                                                            }
                                                                        }
                                                                    } else {
                                                                        if let Some(first) = names.first() {
                                                                            span { class: "font-bold text-text-secondary", "{first}" }
                                                                        }
                                                                        if let Some(second) = names.get(1) {
                                                                            " and "
                                                                            span { class: "font-bold text-text-secondary", "{second}" }
                                                                        }
                                                                        "{rest} · {time}"
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                    DisplayRow::Item(DisplayItem::Messages(group)) => {
                                                        let key = group.messages[0].id.clone();
                                                        let author_hue = author_hues.get(&group.author_id).copied();
                                                        rsx! {
                                                            // The wrapper exists to carry
                                                            // `data-item-key`, which marks the
                                                            // item rows the scroll code
                                                            // measures, since a
                                                            // component cannot carry a DOM
                                                            // attribute directly. It is the
                                                            // keyed list child, so diffing
                                                            // is unchanged.
                                                            div {
                                                                key: "{key}",
                                                                "data-item-key": "{key}",
                                                                class: "msg-group",
                                                                MessageGroupComponent {
                                                                group: group,
                                                                self_member_id: self_member_id,
                                                                member_names: member_names,
                                                                impersonation: impersonation,
                                                                deputy_badges: deputy_badges,
                                                                owner_id: owner_id,
                                                                name_tags: name_tags,
                                                                max_message_size: edit_max_size,
                                                                is_private: edit_is_private,
                                                                edit_trigger: edit_trigger,
                                                                on_react: on_group_react,
                                                                on_request_delete: on_group_request_delete,
                                                                on_edit: on_group_edit,
                                                                on_reply: on_group_reply,
                                                                author_hue: author_hue,
                                                                reactions: reaction_surfaces,
                                                                held: held_marks.read().clone(),
                                                                newcomer_eviction: newcomer_eviction.clone(),
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }})}
                                        }
                                        // Newer-history trigger, mirroring the
                                        // backfill strip at the bottom of a
                                        // held range. Its rows land below the
                                        // view; a start slide past the ceiling
                                        // is compensated by the head reposition.
                                        if history_window.has_newer
                                            && opening_snap_done()
                                            && !room_changed_this_render
                                        {
                                            div { style: "position:relative;height:0;",
                                                div {
                                                    id: "bottom-newer-sentinel",
                                                    style: "position:absolute;bottom:0;height:{BACKFILL_LEAD_PX}px;width:1px;",
                                                    onvisible: {
                                                        let reader_position = reader_position.clone();
                                                        move |evt: dioxus::prelude::Event<VisibleData>| {
                                                            if !evt.data().is_intersecting().unwrap_or(false) {
                                                                return;
                                                            }
                                                            // The reading position bounds the slide.
                                                            remember_reading_position(&reader_position);
                                                            reader_position.extend_newer.set(true);
                                                            // A small `window` lets the ceiling slide
                                                            // the start behind a reader paging down.
                                                            window_items.set(INITIAL_WINDOW_ITEMS);
                                                        }
                                                    },
                                                }
                                            }
                                        }
                                    })
                                }
                                None => {
                                    // No rows: nothing to hold at the end.
                                    reader_position.forget_range();
                                    Some(rsx! {
                                        div { class: "flex flex-col items-center justify-center h-64 text-text-muted",
                                            p { "No messages yet. Start the conversation!" }
                                        }
                                    })
                                }
                            }
                        } else {
                            reader_position.forget_range();
                            None
                        }
                    }
                    // Invisible sentinel right under the newest rendered row,
                    // after the history list and above `#chat-content`'s bottom
                    // padding, so its top edge is that row's bottom (the
                    // newer-history strip before it has no height). Watched by
                    // `observe_newest` and measured by `HistoryDom::end_seen`.
                    div {
                        id: "bottom-sentinel",
                        class: "h-px pointer-events-none",
                    }
                    // Room for the wait dots' dock below the newest message,
                    // while they show (`user_wait_dots.rs`). After the
                    // sentinel, so Latest and the read rule still measure the
                    // message's edge.
                    if current_room_data.is_some() {
                        RoomWaitSpacer {
                            delete_confirmation: wait_covered_by_delete,
                            mobile_sheet: wait_covered_by_sheet,
                        }
                    }
                }
            }
                // The wait dots' dock, 12px above the composer. Before Latest,
                // which paints over it.
                if current_room_data.is_some() {
                    RoomWaitDock {
                        delete_confirmation: wait_covered_by_delete,
                        mobile_sheet: wait_covered_by_sheet,
                    }
                }
                mention_jump::MentionJumpBar {}
                // Latest (#402): shown while the newest message's bottom is off
                // screen, or a held range withholds newer items.
                if !newest_in_view() || reader_position.has_newer.get() {
                    // In the conversation column's frame, so Latest sits at the
                    // column's corner on a wide window and the panel's otherwise.
                    // The frame takes no hits; the button does.
                    div { class: "absolute inset-0 pointer-events-none",
                    div { "data-testid": "latest-frame", class: "conversation-column relative h-full",
                    span { class: "pointer-events-auto",
                    LatestButton {
                        aria_label: "Scroll to latest messages",
                        test_id: "scroll-to-bottom",
                        onclick: {
                            let reader_position = reader_position.clone();
                            move |_| {
                            // The newest message isn't rendered: request the
                            // latest range; the request completes after the
                            // render that swaps it in.
                            if reader_position.has_newer.get() {
                                let reader_position = reader_position.clone();
                                crate::util::defer(move || {
                                    reader_position.request_end(CURRENT_ROOM.peek().owner_key);
                                    crate::util::try_set(window_items, INITIAL_WINDOW_ITEMS);
                                });
                            } else {
                                #[cfg(target_arch = "wasm32")]
                                if let Some(container) = ROOM_HISTORY.container() {
                                    land_at_end(&reader_position, &container);
                                }
                            }
                        }},
                    }
                    }
                    }
                    }
                }
            }

            {
                // Component render read matching the `chat-content` branch above under the same
                // `current_room_data.is_some()` guard (outside memos/effects, so a contended
                // `try_read()` cannot skip subscribing to the eviction warning).
                let picker_newcomer_eviction = if current_room_data.is_some() {
                    message_groups
                        .read()
                        .as_deref()
                        .and_then(|v| v.7.clone())
                } else {
                    None
                };
                rsx! {
                    // The one reaction picker, opened by a message's footer React.
                    ReactionPicker {
                        surfaces: reaction_surfaces,
                        on_react: on_group_react,
                        newcomer_eviction: picker_newcomer_eviction.clone(),
                    }
                    // Below 48rem: the message sheet a row tap, its + or its entry
                    // opens, and what closes it at 48rem, outside the chat or across
                    // a re-key (`mobile_surface.rs`).
                    MobileMessageSheet {
                        surfaces: reaction_surfaces,
                        on_react: on_group_react,
                        on_action: on_mobile_action,
                        newcomer_eviction: picker_newcomer_eviction,
                    }
                }
            }
            MobileSurfaceGuard {
                surfaces: reaction_surfaces,
                contract_key: current_room_data.as_ref().map(|room| room.contract_key),
            }

            // Message input or status
            {
                // Find user's most recent message for up-arrow-to-edit
                let request_edit_last = move |_| {
                    if let Some((groups, _, _, _, _, _, _, _)) = message_groups.read().as_deref() {
                        for item in groups.iter().rev() {
                            if let DisplayItem::Messages(group) = item {
                                if group.is_self {
                                    if let Some(msg) = group.messages.last() {
                                        edit_trigger.set(Some((msg.id.clone(), msg.content_text.clone())));
                                        return;
                                    }
                                }
                            }
                        }
                    }
                };

                // A room still awaiting its initial sync can reach a terminal
                // `RoomSyncStatus::Error` — most importantly the bounded
                // contract-absent case (freenet/river#290), but also a failed
                // GET/PUT send (WebSocket/API error). The loading indicator below is gated
                // on `is_awaiting_initial_sync()`, which stays true while the
                // room holds placeholder state — so without this check it would
                // spin forever. Surface the STORED error report (not a
                // hardcoded "not found") so WebSocket/API failures are not
                // misreported as the room being removed: its short label,
                // explained on hover/focus, with its diagnostics a click away.
                //
                // Scoped to rooms that are STILL awaiting initial sync: a room
                // that already synced real state and later hit some other
                // `Error` (e.g. a transient PUT failure) is handled by the
                // normal `Some(room_data)` arm below.
                let initial_sync_error: Option<ErrorReport> =
                    current_room_data.as_ref().and_then(|room_data| {
                        if !room_data.is_awaiting_initial_sync() {
                            return None;
                        }
                        // A contended read neither returns the status nor
                        // subscribes to SYNC_INFO, so without a retry the
                        // banner would show loading dots until something
                        // unrelated re-rendered (freenet/river#555). The
                        // anchor keeps this render subscribed to the nudge.
                        crate::util::signal_guard::anchor();
                        let read = if banner_sync_read_fails() {
                            None
                        } else {
                            SYNC_INFO.try_read().ok()
                        };
                        let status = match read {
                            Some(si) => si.get_sync_status(&room_data.owner_vk).cloned(),
                            None => {
                                #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
                                crate::test_hooks::note_banner_read_failed();
                                crate::util::signal_guard::schedule_nudge();
                                None
                            }
                        };
                        match status {
                            Some(RoomSyncStatus::Error(report)) => Some(report),
                            _ => None,
                        }
                    });

                // A failed send has no composer to come back to while a
                // notice replaces it: it shows beside the notice instead
                // (`failed_send_notice.rs`).
                let failed_send = |room_data: &crate::room_data::RoomData| rsx! {
                    FailedSendNotice { room: room_data.owner_vk, author: room_data.self_verifying_key() }
                };
                match current_room_data.as_ref() {
                    Some(room_data) if initial_sync_error.is_some() => {
                        let report = initial_sync_error.unwrap();
                        rsx! {
                            {failed_send(room_data)}
                            NoticeColumn {
                                WithTooltip {
                                    tip: report.summary.clone(),
                                    copy: report.diagnostics(),
                                    class: "w-full px-4 py-3 bg-error-bg rounded-lg text-sm text-danger flex items-center gap-3 text-left",
                                    test_id: "room-sync-error",
                                    Icon { width: 16, height: 16, icon: FaTriangleExclamation }
                                    span { "{report.label}" }
                                }
                            }
                        }
                    },
                    Some(room_data) if room_data.is_awaiting_initial_sync() => {
                        rsx! {
                            {failed_send(room_data)}
                            NoticeColumn {
                                div { class: "px-4 py-3 bg-surface rounded-lg text-sm text-text-muted flex items-center gap-3",
                                    SmallDots { test_id: "room-sync-banner-dots" }
                                    span { "Syncing room state from the network. You'll be able to send messages once sync completes." }
                                }
                            }
                        }
                    },
                    Some(room_data) => {
                        match room_data.can_participate() {
                            // Same shape as the notices below: a private room's
                            // messages are encrypted with its secret, and a
                            // message sent without it would not be admitted.
                            Ok(()) if room_data.missing_room_secret() => rsx! {
                                {failed_send(room_data)}
                                NoticeColumn {
                                    div {
                                        "data-testid": "missing-room-secret-notice",
                                        class: "px-4 py-3 bg-error-bg text-danger rounded-lg text-sm",
                                        "This private room's key hasn't reached this device yet, so you can't send messages here until it does."
                                    }
                                }
                            },
                            Ok(()) if room_data.self_verifying_key().is_some() => {
                                let composer_room = room_data.owner_vk;
                                let composer_author = room_data.self_verifying_key().unwrap();
                                let max_msg_size = room_data.room_state.configuration.configuration.max_message_size;
                                let room_is_private = room_data.is_private();
                                // Mentionable members for the @ autocomplete: every member
                                // with a (decrypted) nickname except self, sorted by name.
                                // Public half only. `can_participate` already
                                // returned Ok, so this is Some here; kept as an
                                // Option so an absent key would merely leave
                                // self in the mention list instead of panicking.
                                let self_id = room_data.self_member_id();
                                let mut mention_members: Vec<(MemberId, String)> =
                                    present_member_infos(&room_data.room_state)
                                    .into_iter()
                                    .filter(|ami| Some(ami.member_info.member_id) != self_id)
                                    .map(|ami| {
                                        (
                                            ami.member_info.member_id,
                                            display_nickname(
                                                &ami.member_info.preferred_nickname,
                                                &room_data.secrets,
                                            ),
                                        )
                                    })
                                    // `display_nickname` never returns an empty
                                    // string, so the old is-empty filter became
                                    // dead: the placeholder is what to exclude.
                                    .filter(|(_, name)| name != crate::util::display_name::UNNAMED)
                                    .collect();
                                mention_members
                                    .sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
                                // Tags for the autocomplete rows whose names collide
                                // (freenet/river#1213).
                                let composer_name_tags = crate::util::name_collision::name_tags_for_room(
                                    &room_data.room_state,
                                    &room_data.owner_vk,
                                    &room_data.secrets,
                                );
                                rsx! {
                                    // Only for a newcomer in an open room: what the
                                    // 2-message limit is, and which of their own
                                    // messages it dropped (#1119).
                                    newcomer_limit::NewcomerLimitNotice { room: room_data.owner_vk }
                                    MessageInput {
                                        room: composer_room,
                                        author: composer_author,
                                        replying_to: replying_to,
                                        reply_focus_seq: reply_focus_seq,
                                        on_request_edit_last: request_edit_last,
                                        max_message_size: max_msg_size,
                                        is_private: room_is_private,
                                        members: mention_members,
                                        name_tags: composer_name_tags,
                                    }
                                }
                            },
                            // `can_participate` is Ok only with a key (see
                            // `IdentityUnavailable` below).
                            Ok(()) => rsx! {},
                            Err(SendMessageError::UserNotMember) => {
                                // `can_participate` reports IdentityUnavailable
                                // (below), never UserNotMember, when the key is
                                // absent — so this is Some. Matched rather than
                                // unwrapped so an absent key renders nothing
                                // instead of panicking the whole conversation.
                                // An open-admission member the room pruned: the
                                // next message re-admits with the same key.
                                let readmit_note = if room_data.is_pruned_open_member() {
                                    crate::public_join::readmit_note_for(room_data)
                                } else {
                                    None
                                };
                                match (readmit_note, room_data.self_verifying_key()) {
                                    (Some(note), _) => {
                                        let join_key = crate::public_room::owner_key_b58(&room_data.owner_vk);
                                        rsx! {
                                            {failed_send(room_data)}
                                            {rsx! {
                                                crate::components::viewed_room::JoinComposer {
                                                    key: "{join_key}",
                                                    owner_vk: room_data.owner_vk,
                                                    note,
                                                    readmit: true,
                                                }
                                            }}
                                        }
                                    },
                                    (None, Some(user_vk)) => rsx! {
                                        {failed_send(room_data)}
                                        NotMemberNotification {
                                            user_verifying_key: user_vk
                                        }
                                    },
                                    (None, None) => rsx! {},
                                }
                            },
                            Err(SendMessageError::UserBanned) => rsx! {
                                {failed_send(room_data)}
                                NoticeColumn {
                                    div {
                                        "data-testid": "banned-notice",
                                        class: "px-4 py-3 bg-error-bg text-danger rounded-lg text-sm",
                                        "You have been banned from sending messages in this room."
                                    }
                                }
                            },
                            // Same shape as the banned notice above: the
                            // composer is replaced by an explanation.
                            // `NotMemberNotification` cannot be used here — it
                            // needs the verifying key, which is what is missing.
                            Err(SendMessageError::IdentityUnavailable) => rsx! {
                                {failed_send(room_data)}
                                NoticeColumn {
                                    div {
                                        "data-testid": "identity-unavailable-notice",
                                        class: "px-4 py-3 bg-error-bg text-danger rounded-lg text-sm",
                                        "This device doesn't hold your key for this room, so you can't send messages here."
                                    }
                                }
                            },
                        }
                    },
                    None => rsx! {
                        // Mobile: show hamburger to access room list even with no room selected
                        div { class: "md:hidden flex-shrink-0 flex items-center justify-between px-3 py-3 border-b border-border bg-panel",
                            button {
                                // `relative` anchors the unread badge overlay.
                                class: "relative p-2 rounded-lg text-text-muted hover:text-accent hover:bg-surface transition-colors",
                                "data-testid": "hamburger-rooms-button",
                                // Count in the button's own accessible name; the badge
                                // below is visual-only (see the room-header hamburger).
                                "aria-label": if panel_unread().count > 0 {
                                    format!("Open room list, {} unread", panel_unread().count)
                                } else {
                                    "Open room list".to_string()
                                },
                                onclick: move |_| crate::util::defer(move || *MOBILE_VIEW.write() = MobileView::Rooms),
                                {line_icon(MENU_ICON_PATH, 20)}
                                // Same unread-elsewhere badge as the room-header
                                // hamburger; with no room selected every room's
                                // unread (plus DMs) counts.
                                CountBadge { count: panel_unread().count, quiet: !panel_unread().alerts, position: "top-0 right-0", testid: "hamburger-unread-badge" }
                            }
                            crate::components::mentions_inbox::MentionsInboxButton {
                                testid: "header-mentions-button",
                                class: "",
                            }
                        }
                        // freenet/river#509: this panel is the ONLY thing a
                        // phone user can see while rooms load — below 768px the
                        // rail that carries #397's loading / migrating / failed
                        // states is `display:none`, not unmounted, and the
                        // default mobile view is Chat. Rendering the Welcome
                        // copy unconditionally therefore told a mid-load user
                        // they had no rooms, and hid a FAILED load (and its
                        // Retry button) behind advice to create one.
                        //
                        // Branches on the SAME call the rail makes, so the two
                        // surfaces cannot disagree. Viewport-independent on
                        // purpose: the desktop centre panel had the same
                        // false-empty text.
                        //
                        // Every arm keeps the two things that are useful in any
                        // state: the #159 quickstart invite link (a brand-new
                        // user has `room_count == 0`, so they are in the
                        // unresolved states for the whole load window and would
                        // otherwise lose their only onboarding affordance) and
                        // the connection pill. The pill matters MOST here: a
                        // node that never connects leaves `ROOMS_LOAD_STATE` at
                        // its `Loading` default indefinitely — `begin_load_attempt`,
                        // which arms the 60s backstop, runs only after a
                        // successful connect — so without the pill that user
                        // would watch loading dots with nothing telling them the
                        // socket is down (#509).
                        match crate::components::room_list::current_room_list_display() {
                            crate::components::room_list::RoomListDisplay::Loading => rsx! {
                                div {
                                    class: "flex-1 flex flex-col items-center justify-center gap-3 text-center p-8",
                                    "data-testid": "conversation-rooms-loading",
                                    WaveDots { test_id: "conversation-rooms-loading-dots" }
                                    span { class: "text-sm text-text-muted", "Loading your rooms" }
                                    NoRoomFooter {}
                                }
                            },
                            crate::components::room_list::RoomListDisplay::Migrating => rsx! {
                                div {
                                    class: "flex-1 flex flex-col items-center justify-center gap-3 text-center p-8",
                                    "data-testid": "conversation-rooms-migrating",
                                    WaveDots { test_id: "conversation-rooms-migrating-dots" }
                                    span { class: "text-sm text-text-muted", "Migrating your rooms" }
                                    span { class: "text-xs text-text-muted opacity-70", "(one-time step after an update)" }
                                    NoRoomFooter {}
                                }
                            },
                            crate::components::room_list::RoomListDisplay::LoadFailed => rsx! {
                                div {
                                    class: "flex-1 flex flex-col items-center justify-center gap-3 text-center p-8",
                                    "data-testid": "conversation-rooms-error",
                                    span { class: "text-sm text-text-muted", "Couldn't load your rooms" }
                                    span { class: "text-xs text-text-muted opacity-70", "Check your connection and try again." }
                                    button {
                                        "data-testid": "conversation-rooms-retry-button",
                                        class: "flex items-center justify-center gap-2 px-3 py-2 rounded-lg text-sm text-text-muted bg-surface hover:bg-surface-hover transition-colors",
                                        // Same entry point as the rail's Retry.
                                        // Safe to call directly — `retry_rooms_load`
                                        // defers its signal write and spawns via
                                        // setTimeout(0) (Dioxus signal-safety rules).
                                        onclick: move |_| crate::components::app::chat_delegate::retry_rooms_load(),
                                        span { "Retry" }
                                    }
                                    NoRoomFooter {}
                                }
                            },
                            // The load resolved and there really are no rooms,
                            // or rooms exist and none is selected yet: today's
                            // screen, unchanged. Spelled out rather than `_` so
                            // a future variant is a compile error here instead
                            // of silently falling back to "you have no rooms" —
                            // which is the #397 -> #509 story exactly.
                            crate::components::room_list::RoomListDisplay::Empty
                            | crate::components::room_list::RoomListDisplay::List => rsx! {
                                // Scrolls when a short window cannot hold it all, from its top.
                                div { class: "flex-1 min-h-0 overflow-y-auto flex flex-col items-center [justify-content:safe_center] text-center p-6 md:p-8",
                                    img {
                                        class: "w-16 h-16 md:w-24 md:h-24 mb-4 md:mb-6 opacity-50 flex-shrink-0",
                                        src: asset!("/assets/river_logo.svg"),
                                        alt: "River Logo"
                                    }
                                    h1 { class: "text-2xl font-semibold text-text mb-2",
                                        "{river_discover::start::TITLE}"
                                    }
                                    p { class: "text-sm md:text-base text-text-muted max-w-sm",
                                        "{river_discover::start::WHAT_RIVER_IS}"
                                    }
                                    StartButtons {}
                                    NoRoomFooter { more: true }
                                    WelcomeWaitSlot {}
                                }
                            },
                        }
                    },
                }
            }

            // Delete confirmation modal
            if pending_delete.read().is_some() {
                div {
                    class: "fixed inset-0 bg-black/50 flex items-center justify-center z-50",
                    onclick: move |_| crate::util::defer(move || { crate::util::try_set(pending_delete, None); }),
                    crate::modal_a11y::DialogA11yGuard {
                        dialog_id: "delete-message-modal".to_string(),
                        on_close: Some(on_close_delete_modal),
                    }
                    div {
                        id: "delete-message-modal",
                        role: "dialog",
                        "aria-modal": "true",
                        "aria-labelledby": "delete-message-modal-title",
                        tabindex: "-1",
                        class: "bg-panel rounded-xl shadow-xl border border-border p-6 max-w-sm mx-4",
                        onclick: move |e| e.stop_propagation(),
                        h3 {
                            id: "delete-message-modal-title",
                            class: "text-[16px] font-semibold text-text mb-2",
                            "Delete Message?"
                        }
                        p { class: "text-text-muted text-[13px] mb-4",
                            "{DELETE_MESSAGE_WARNING}"
                        }
                        if let (Some(room_vk), Some(msg_id)) = (
                            CURRENT_ROOM.peek().owner_key,
                            pending_delete.read().as_ref().cloned(),
                        ) {
                            newcomer_limit::DeleteEvictionWarning {
                                room: room_vk,
                                message_id: msg_id,
                            }
                        }
                        div { class: "flex gap-3 justify-end",
                            button {
                                class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                                onclick: move |_| crate::util::defer(move || { crate::util::try_set(pending_delete, None); }),
                                "Cancel"
                            }
                            button {
                                class: "px-4 py-2 rounded-lg bg-danger hover:bg-danger-hover text-white transition-colors",
                                onclick: move |_| {
                                    let msg_id_opt = pending_delete.peek().clone();
                                    if let Some(msg_id) = msg_id_opt {
                                        handle_delete_message(msg_id);
                                    }
                                    crate::util::defer(move || { crate::util::try_set(pending_delete, None); });
                                },
                                "Delete"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The delete dialog's explanation. Deleting hides the message; its bytes stay
/// in the room state until the room's message limit drops them, and members
/// keep whatever they already received (freenet/river#821).
const DELETE_MESSAGE_WARNING: &str = "This action cannot be undone. The message will be hidden for everyone in this room. A copy stays in the room's data until newer messages push it out, and members may keep copies of their own.";

/// Position of an open reactor list. Stored as one signal so the flip, the
/// anchor, and the caps update together.
#[derive(Clone, PartialEq)]
struct ReactionOwnersPopover {
    key: String,
    /// The row's `msg-{id}` suffix, for a focus fallback when the chip is gone.
    message_id: String,
    above: bool,
    align_right: bool,
    max_h: f64,
    max_w: f64,
}

const REACTION_OWNERS_POPOVER_HEIGHT_PX: f64 = 160.0;

/// The last `pointerdown` on a control: its `pointerType`, and when (ms). A
/// click reads it to learn what pressed it. Not a signal: nothing renders
/// from it.
type PressRecord = Rc<std::cell::RefCell<Option<(String, f64)>>>;

/// A press older than this belongs to some other gesture: a press dragged
/// off the control (no click, and no `pointercancel` either), followed later
/// by a click that had no press of its own.
const PRESS_FRESH_MS: f64 = 1500.0;

/// How far a press may wander and still be a tap, in CSS px.
const TAP_SLOP_PX: f64 = 10.0;

/// Monotonic milliseconds (`performance.now()`), so a wall-clock change
/// cannot make a press look fresh or stale.
fn now_ms() -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|window| window.performance())
            .map_or(0.0, |performance| performance.now())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        0.0
    }
}

fn record_press(record: &PressRecord, pointer_type: String) {
    *record.borrow_mut() = Some((pointer_type, now_ms()));
}

/// The `pointerType` of the control's own press, if it was recent. Consumes
/// the record either way, so one press answers one click.
fn take_fresh_press(record: &PressRecord) -> Option<String> {
    record
        .borrow_mut()
        .take()
        .filter(|(_, at)| now_ms() - at <= PRESS_FRESH_MS)
        .map(|(pointer_type, _)| pointer_type)
}

/// How long a finger rests on a reaction chip before its reactor list opens.
const CHIP_HOLD_MS: u64 = 500;

/// How long after a hold's lift its click may still come. Past this the
/// lift sent none, and the next click is a press of its own.
const CHIP_HOLD_RELEASE_MS: u64 = 400;

/// How long after a hold FIRES its lift's click may still be swallowed.
/// Bounds a hold whose lift never arrives on the chip (a pen lifted over the
/// list's backdrop, a cancel that is not delivered). A finger held longer
/// than this reacts on lift's click only if it lands on the backdrop, which
/// closes the list: no reaction either way.
const CHIP_HOLD_STALE_MS: u64 = 10_000;

/// A finger or pen held on a reaction chip, at any width, opens its reactor
/// list (#714, #1246): a press reacts, and touch has no hover `title`.
/// Not a signal: nothing renders from it.
#[derive(Default)]
struct ChipHold {
    /// The chip of the press being timed.
    pending: Option<String>,
    /// That press, which a later press outdates.
    generation: u32,
    /// The chip whose hold opened the list. The click its lift sends is not
    /// a press, wherever it lands: on the chip, or on the list's backdrop,
    /// which by then covers the chip.
    held: Option<String>,
    /// The latest press was a finger or pen: its long-press raises a native
    /// context menu (Chrome on Android) that must not cover the list. A
    /// mouse's right-click keeps its menu.
    touch: bool,
}

impl ChipHold {
    /// A pointer went down on `key`. The generation to time, if this press
    /// can become a hold.
    fn press(&mut self, key: &str, pointer_type: &str) -> Option<u32> {
        self.held = None;
        self.pending = None;
        self.generation = self.generation.wrapping_add(1);
        self.touch = matches!(pointer_type, "touch" | "pen");
        if !self.touch {
            return None;
        }
        self.pending = Some(key.to_string());
        Some(self.generation)
    }

    /// Whether a `contextmenu` on the chip belongs to a finger or pen press.
    fn suppress_context_menu(&self) -> bool {
        self.touch
    }

    /// The press lifted or left the chip before it fired.
    fn cancel(&mut self) {
        self.pending = None;
    }

    /// The browser cancelled the press (a scroll took it): it sends
    /// `pointercancel`, not `pointerup`, and no click follows. Forgets a hold
    /// that already fired too, or the next tap on the list's backdrop would
    /// be taken for that hold's lift and ignored.
    fn abort(&mut self) {
        self.pending = None;
        self.held = None;
    }

    /// The timer for `generation` ran out. The chip whose list opens, if
    /// that press is still down.
    fn fire(&mut self, generation: u32) -> Option<String> {
        if self.generation != generation {
            return None;
        }
        let key = self.pending.take()?;
        self.held = Some(key.clone());
        Some(key)
    }

    /// The pointer lifted. If its hold opened the list, the generation to
    /// [`expire`](Self::expire) should no click follow.
    fn lift(&mut self) -> Option<u32> {
        self.pending = None;
        self.held.as_ref().map(|_| self.generation)
    }

    /// No click followed the lift of `generation`'s hold.
    fn expire(&mut self, generation: u32) {
        if self.generation == generation {
            self.held = None;
        }
    }

    /// A click on `key` or on its list's backdrop: whether it is the lift
    /// of the hold that opened that chip's list.
    fn take_release(&mut self, key: &str) -> bool {
        self.pending = None;
        self.held.take().is_some_and(|held| held == key)
    }
}

/// Where the reactor list for a chip opens, from a point on the chip (its
/// centre, for a held finger and for Shift+Enter): below unless there is
/// more room above, and toward whichever side of the window has more room.
fn reaction_owners_popover_at(
    key: String,
    message_id: String,
    x: f64,
    y: f64,
) -> ReactionOwnersPopover {
    let (above, max_h) = vertical_placement(y, REACTION_OWNERS_POPOVER_HEIGHT_PX);
    let win_w = web_sys::window()
        .and_then(|w| w.inner_width().ok())
        .and_then(|v| v.as_f64())
        .unwrap_or(400.0);
    let space_right = (win_w - x - 8.0).max(128.0);
    let space_left = (x - 8.0).max(128.0);
    let align_right = space_left > space_right;
    let max_w = if align_right { space_left } else { space_right };
    ReactionOwnersPopover {
        key,
        message_id,
        above,
        align_right,
        max_h,
        max_w,
    }
}

/// The centre of `element`, in client coordinates.
fn centre_of(element: &web_sys::Element) -> (f64, f64) {
    let rect = element.get_bounding_client_rect();
    (
        rect.left() + rect.width() / 2.0,
        rect.top() + rect.height() / 2.0,
    )
}

/// The centre of the element with this id, in client coordinates.
fn element_centre(id: &str) -> Option<(f64, f64)> {
    let element = web_sys::window()?.document()?.get_element_by_id(id)?;
    Some(centre_of(&element))
}

fn reaction_owners_dialog_id(key: &str) -> String {
    format!("reaction-owners-{key}")
}

fn reaction_chip_id(key: &str) -> String {
    format!("reaction-chip-{key}")
}

/// Focus without scrolling. Moving focus between a chip and its list must not
/// move the history: only an arrival does (history-scrolling.md).
#[cfg(target_arch = "wasm32")]
fn focus_without_scrolling(element: &web_sys::Element) -> bool {
    let Some(element) = element.dyn_ref::<web_sys::HtmlElement>() else {
        return false;
    };
    let options = web_sys::FocusOptions::new();
    options.set_prevent_scroll(true);
    element.focus_with_options(&options).is_ok()
}

/// Whether a popover of `height` opened at viewport `y` goes above (only when
/// it doesn't fit below and there is more room above, within the chat
/// scrollport), and its max height: the space on that side less the 8px gap
/// each way, so an `overflow-y-auto` popover scrolls instead of clipping (#402).
fn vertical_placement(y: f64, height: f64) -> (bool, f64) {
    let (scroll_top, scroll_bottom) = chat_scrollport_bounds();
    placement_within(scroll_top, scroll_bottom, y, y, height)
}

/// [`vertical_placement`] for a popover hung off an element spanning viewport
/// `top..bottom` (it opens below from `bottom`, or above from `top`), inside a
/// scrollport spanning `scroll_top..scroll_bottom`. Pure for native tests.
fn placement_within(
    scroll_top: f64,
    scroll_bottom: f64,
    top: f64,
    bottom: f64,
    height: f64,
) -> (bool, f64) {
    let (below, above_space) = (scroll_bottom - bottom, top - scroll_top);
    let above = below < height && above_space > below;
    let max_h = ((if above { above_space } else { below }) - 16.0).max(1.0);
    (above, max_h)
}

thread_local! {
    /// The edit form (by element id) whose next mount brings it into the
    /// history's view. Set when it opens and taken by its first mount, so a
    /// later re-mount (a re-render, a group re-key) never moves the reader
    /// again.
    static REVEAL_ON_MOUNT: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Ask the next mount of the element `id` to bring it into view.
fn request_reveal(id: String) {
    REVEAL_ON_MOUNT.with(|r| *r.borrow_mut() = Some(id));
}

/// Whether this mount of `id` is the one its opening asked to reveal; true
/// at most once per [`request_reveal`].
fn take_reveal(id: &str) -> bool {
    REVEAL_ON_MOUNT.with(|r| {
        let mut r = r.borrow_mut();
        let wanted = r.as_deref() == Some(id);
        if wanted {
            r.take();
        }
        wanted
    })
}

/// Bring the element `id` into the room history's view, if its opening asked
/// for that and this is the first mount since ([`request_reveal`]). Only the
/// history's `scrollTop` moves, by the least that shows it ([`reveal_shift`]):
/// `scrollIntoView` would also scroll `overflow: hidden` ancestors (the
/// history's `scrollLeft`, the app root on a short phone view), which nothing
/// scrolls back. After the mount's task, so the layout is the new one.
fn reveal_once_in_history(id: String) {
    if !take_reveal(&id) {
        return;
    }
    crate::util::safe_spawn_local(async move {
        let Some(document) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        let (Some(el), Some(history)) = (
            document.get_element_by_id(&id),
            document.get_element_by_id("chat-scroll-container"),
        ) else {
            return;
        };
        let (r, view) = (
            el.get_bounding_client_rect(),
            history.get_bounding_client_rect(),
        );
        let shift = reveal_shift(
            r.top(),
            r.bottom(),
            view.top(),
            view.bottom(),
            REVEAL_MARGIN_PX,
        );
        if shift != 0 {
            history.set_scroll_top(history.scroll_top() + shift);
        }
    });
}

/// Space kept between a revealed popover and the history's edge.
const REVEAL_MARGIN_PX: f64 = 8.0;

/// How far to scroll the history (positive: down) so an element spanning
/// viewport `top..bottom` is inside `view_top..view_bottom` with `margin` to
/// spare: the least move that shows its bottom, never so far that its top
/// leaves the view; or up to show its top. Zero when it is already in view.
fn reveal_shift(top: f64, bottom: f64, view_top: f64, view_bottom: f64, margin: f64) -> i32 {
    let below = bottom + margin - view_bottom;
    let above = view_top + margin - top;
    if below > 0.0 {
        below.min((top - margin - view_top).max(0.0)).ceil() as i32
    } else if above > 0.0 {
        -(above.ceil() as i32)
    } else {
        0
    }
}

fn chat_scrollport_bounds() -> (f64, f64) {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("chat-scroll-container"))
        .map(|el| {
            let rect = el.get_bounding_client_rect();
            (rect.top(), rect.bottom())
        })
        .unwrap_or((60.0, 600.0))
}

/// A ⚠ or 🛡 beside a name, its tooltip also its accessible label.
fn name_mark(
    testid: &'static str,
    class: &'static str,
    tooltip: String,
    glyph: &'static str,
) -> Element {
    rsx! {
        span { "data-testid": testid, role: "img", class, title: "{tooltip}", "aria-label": "{tooltip}", {glyph} }
    }
}

/// A role mark beside a name drawn as a line icon (the deputy's shield, as
/// in the member list), its tooltip also its accessible label.
fn name_icon_mark(testid: &'static str, tooltip: String, icon_path: &'static str) -> Element {
    rsx! {
        span {
            "data-testid": testid,
            role: "img",
            class: "inline-flex self-center text-text-muted cursor-default",
            title: "{tooltip}",
            "aria-label": "{tooltip}",
            {line_icon(icon_path, 13)}
        }
    }
}

/// A role tag after an author's name ("OWNER", "DEPUTY"): small outlined
/// caps, an optional line icon, its tooltip also its accessible label.
fn name_tag(
    testid: &'static str,
    tooltip: String,
    icon_path: Option<&'static str>,
    label: &'static str,
) -> Element {
    rsx! {
        span {
            "data-testid": testid,
            role: "img",
            class: "self-center inline-flex items-center gap-[3px] px-[5px] leading-4 text-[10.5px] font-bold uppercase tracking-[0.03em] text-text-secondary border border-border-hover rounded cursor-default",
            title: "{tooltip}",
            "aria-label": "{tooltip}",
            if let Some(path) = icon_path {
                {line_icon(path, 11)}
            }
            {label}
        }
    }
}

/// Someone who reacted, as the row shows them.
#[derive(Clone, Debug, PartialEq)]
struct Reactor {
    /// Their nickname, or "You".
    name: String,
    warning: Option<ImpersonationWarning>,
    badge: Option<DeputyBadge>,
}

/// One of a message's reactions: the emoji and who made it, in the order
/// the row's chips show them.
#[derive(Clone, Debug, PartialEq)]
struct RowReaction {
    emoji: String,
    /// The reader is among them.
    mine: bool,
    reactors: Vec<Reactor>,
}

/// A reactor's ⚠ and 🛡, after their name in a chip's reactor list.
fn reactor_marks(reactor: &Reactor) -> Element {
    rsx! {
        {reactor.warning.as_ref().map(|warning| name_mark("reaction-owner-impersonation-warning", "cursor-default", warning.tooltip(), crate::util::confusable::WARNING_GLYPH))}
        {reactor.badge.as_ref().map(|badge| name_icon_mark("reaction-owner-deputy-badge", badge.tooltip(), SHIELD_ICON_PATH))}
    }
}

/// ⚠ and 🛡 for one reactor. `reactor_id` is the member whose name is shown.
fn reaction_owner_marks(
    reactor_id: MemberId,
    display_name: &str,
    impersonation: &ImpersonationChecker,
    owner_id: MemberId,
    deputy_badges: &HashMap<MemberId, DeputyBadge>,
) -> (Option<ImpersonationWarning>, Option<DeputyBadge>) {
    (
        impersonation_warning_for_display(
            impersonation,
            reactor_id,
            display_name,
            privilege_in_view(reactor_id, owner_id, deputy_badges),
        ),
        deputy_badges.get(&reactor_id).cloned(),
    )
}

/// A message's reactions in standing-history order, each with who made it
/// ("You" for the reader, never checked for impersonation; everyone else
/// with the same ⚠ / 🛡 as the author line).
fn reactions_by_emoji(
    reactions: &HashMap<String, Vec<MemberId>>,
    order: &[String],
    self_member_id: Option<MemberId>,
    member_names: &HashMap<MemberId, String>,
    impersonation: &ImpersonationChecker,
    owner_id: MemberId,
    deputy_badges: &HashMap<MemberId, DeputyBadge>,
    name_tags: &NameTags<MemberId>,
) -> Vec<RowReaction> {
    order
        .iter()
        .filter_map(|emoji| reactions.get_key_value(emoji))
        .map(|(emoji, reactors)| RowReaction {
            emoji: emoji.clone(),
            mine: self_member_id.is_some_and(|me| reactors.contains(&me)),
            reactors: reactors
                .iter()
                .map(|reactor_id| {
                    let is_you = Some(*reactor_id) == self_member_id;
                    let name = if is_you {
                        "You".to_string()
                    } else {
                        member_names
                            .get(reactor_id)
                            .cloned()
                            .unwrap_or_else(|| "Unknown".to_string())
                    };
                    let (warning, badge) = if is_you {
                        (None, deputy_badges.get(reactor_id).cloned())
                    } else {
                        reaction_owner_marks(
                            *reactor_id,
                            &name,
                            impersonation,
                            owner_id,
                            deputy_badges,
                        )
                    };
                    // The tag is added after the ⚠ check, which must see
                    // the bare name.
                    let name = if is_you {
                        name
                    } else {
                        tagged(&name, name_tags.get(*reactor_id))
                    };
                    Reactor {
                        name,
                        warning,
                        badge,
                    }
                })
                .collect(),
        })
        .collect()
}

/// A reply's snapshot of the message it answers. Cleaned (mentions -> @name,
/// markdown stripped) BEFORE truncating, so the stored preview is plain text
/// and no consumer (UI, CLI, old client) ever sees a raw token, even one that
/// would have crossed the truncation boundary.
fn reply_preview(text: &str, member_names: &HashMap<MemberId, String>) -> String {
    clean_reply_preview(text, member_names)
        .chars()
        .take(100)
        .collect()
}

/// Build a disambiguated accessible name for an action targeting a specific
/// author's message, e.g. `"Reply to Alice: hello world"`.
pub(super) fn message_action_label(
    action: &str,
    preposition: &str,
    author_name: &str,
    snippet: &str,
) -> String {
    let author = author_name.trim();
    let snippet = snippet.trim();
    match (author.is_empty(), snippet.is_empty()) {
        (false, false) => format!("{action} {preposition} {author}: {snippet}"),
        (false, true) => format!("{action} {preposition} {author}"),
        (true, false) => format!("{action}: {snippet}"),
        (true, true) => action.to_string(),
    }
}

/// Build a disambiguated accessible name for an own-message action (`Edit
/// message`, `Delete message`), e.g. `"Edit message: hello world"`.
fn own_message_action_label(action: &str, snippet: &str) -> String {
    let snippet = snippet.trim();
    if snippet.is_empty() {
        action.to_string()
    } else {
        format!("{action}: {snippet}")
    }
}

/// Build an accessible name for the newcomer ban button identifying the author.
fn ban_newcomer_label(author_name: &str) -> String {
    let author = author_name.trim();
    if author.is_empty() {
        "Ban newcomer".to_string()
    } else {
        format!("Ban newcomer {author}")
    }
}

/// One author's run of messages. It renders again only when its props change,
/// not on every render of the conversation: the props compare by value, and the
/// handlers are `Conversation`'s `use_callback`s, which stay the same. So
/// anything its render reads must be a prop or a signal; any other input would
/// go stale.
/// Save from the edit form, by Enter or the button. From a deferred closure
/// only: `on_edit` queues the edit (`edit_message_now`) and this writes the
/// form's signals. `edit` is the changed text, or `None` when nothing
/// changed. A queued or unchanged edit closes the form; a refused one keeps
/// it open, with what was typed and why, to be saved again.
fn save_edit_now(
    on_edit: Callback<(ed25519_dalek::VerifyingKey, MessageId, String), Result<(), String>>,
    mut editing_message: Signal<Option<String>>,
    mut edit_error: Signal<Option<String>>,
    edit: Option<(ed25519_dalek::VerifyingKey, MessageId, String)>,
) {
    // Bail if `MessageGroupComponent` unmounted or the edit form was already
    // closed (prevents duplicate edit submissions on rapid double Enter/Save
    // and avoids invoking `on_edit` after unmount).
    let Ok(editing) = editing_message.try_peek() else {
        return;
    };
    if editing.is_none() {
        return;
    }
    drop(editing);
    if let Some(edit) = edit {
        if let Err(reason) = on_edit.call(edit) {
            if let Ok(mut err) = edit_error.try_write() {
                *err = Some(reason);
            }
            return;
        }
    }
    if let Ok(mut err) = edit_error.try_write() {
        *err = None;
    }
    if let Ok(mut editing) = editing_message.try_write() {
        *editing = None;
    }
}

#[component]
fn MessageGroupComponent(
    group: MessageGroup,
    /// `None` when this build holds no locally-known identity for the room.
    /// Only cosmetics depend on it here (own-reaction highlight, excluding
    /// yourself from the @mention list), and each degrades to the "not me"
    /// answer.
    self_member_id: Option<MemberId>,
    member_names: Rc<HashMap<MemberId, String>>,
    impersonation: ImpersonationChecker,
    deputy_badges: HashMap<MemberId, DeputyBadge>,
    owner_id: MemberId,
    /// Member-ID tags for colliding names (freenet/river#1213). Holds only the
    /// tagged members, so it is small to clone and compare.
    name_tags: std::rc::Rc<NameTags<MemberId>>,
    /// Room max message size in ENCODED content bytes — bounds the edit
    /// action body (`RoomMessageBody::measure_edit`), not the raw text.
    max_message_size: usize,
    /// Whether the room is private (encrypted edits carry the AES-GCM tag).
    is_private: bool,
    edit_trigger: Signal<Option<(String, String)>>,
    on_react: EventHandler<(MessageId, String)>,
    on_request_delete: EventHandler<MessageId>,
    /// Queues the edit, from a deferred closure; `Err` is why it was not
    /// queued (`edit_message_now`).
    on_edit: Callback<(ed25519_dalek::VerifyingKey, MessageId, String), Result<(), String>>,
    on_reply: EventHandler<(ed25519_dalek::VerifyingKey, ReplyContext)>,
    /// The author's avatar hue under this viewer's salt for the room, or
    /// `None` for the neutral disc (no salt yet, or an author the room no
    /// longer lists).
    author_hue: Option<u16>,
    /// The conversation's reaction picker and open reactor list, passed on
    /// to the footers and never read here, so the picker opening or closing
    /// renders no group (#830).
    reactions: ReactionSurfaces,
    /// Own messages not sent yet (`held_marks`); empty almost always.
    held: Rc<HeldMarks>,
    newcomer_eviction: Option<Rc<newcomer_limit::NewcomerEviction>>,
) -> Element {
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    crate::test_hooks::note_message_group_render();
    let header_time = header_time_labels(&group);
    let is_self = group.is_self;
    // Checked before a deferred call of one of `Conversation`'s handlers.
    let mounted = move || reactions.mounted();

    // This group's open reactor list. At most one list or picker is open in
    // the conversation: opening a list closes the picker and is recorded in
    // `reactions`, so that opening the picker closes the list.
    let open_reaction_owners: Signal<Option<ReactionOwnersPopover>> = use_signal(|| None);
    {
        let live_owner_keys: HashSet<String> = group
            .messages
            .iter()
            .flat_map(|msg| {
                let id = msg.id.clone();
                msg.reactions
                    .keys()
                    .map(move |emoji| format!("{id}:{emoji}"))
            })
            .collect();
        let owners_stale = open_reaction_owners
            .read()
            .as_ref()
            .is_some_and(|popup| !live_owner_keys.contains(&popup.key));
        if owners_stale {
            crate::util::defer(move || {
                let still = open_reaction_owners.try_peek().is_ok_and(|open| {
                    open.as_ref()
                        .is_some_and(|popup| !live_owner_keys.contains(&popup.key))
                });
                if still {
                    crate::util::try_set(open_reaction_owners, None);
                }
            });
        }
    }
    // A finger resting on a reaction chip in this group; see `ChipHold`.
    let chip_hold = use_hook(|| Rc::new(std::cell::RefCell::new(ChipHold::default())));
    {
        // (key, message id) of the list that was open on the last run.
        let owners_focus = use_hook(|| Rc::new(std::cell::RefCell::new(None::<(String, String)>)));
        use_effect(move || {
            // An infallible read, deliberately. `open_reaction_owners` is this
            // component's own `use_signal`, written only from `defer()`
            // callbacks, so no write borrow can be live while this effect
            // runs, and the render body reads it the same way. `try_read()`
            // would add a failure path, plus the anchor and nudge
            // (dioxus-signal-safety.md, freenet/river#555) to keep the effect
            // subscribed through it, for contention that cannot happen here.
            let current = open_reaction_owners
                .read()
                .as_ref()
                .map(|popup| (popup.key.clone(), popup.message_id.clone()));
            let previous = owners_focus.replace(current.clone());
            #[cfg(not(target_arch = "wasm32"))]
            let _ = previous;
            #[cfg(target_arch = "wasm32")]
            if current != previous {
                crate::util::defer(move || {
                    let Some(document) = web_sys::window().and_then(|window| window.document())
                    else {
                        return;
                    };
                    if let Some((key, _)) = current {
                        if let Some(dialog) =
                            document.get_element_by_id(&reaction_owners_dialog_id(&key))
                        {
                            focus_without_scrolling(&dialog);
                        }
                        return;
                    }
                    let Some((key, message_id)) = previous else {
                        return;
                    };
                    // Closed because the picker or the mobile sheet opened
                    // (React from the keyboard, a tap below 48rem): focus
                    // stays where the reader put it, never pulled out of
                    // either.
                    if reaction_picker_is_open() || mobile_surface_is_open() {
                        return;
                    }
                    if let Some(chip) = document.get_element_by_id(&reaction_chip_id(&key)) {
                        focus_without_scrolling(&chip);
                        return;
                    }
                    // The chip is gone: Remove took the only reaction with that
                    // emoji. Focus stays on the message's reaction line.
                    reaction_focus::focus_reaction_line(&message_id, None);
                });
            }
        });
    }
    // A chip the standing order moves, or its open list, keeps the focus it
    // had: measured here, before this render's edits reach the DOM.
    reaction_focus::keep_across_patch(group.messages.iter().map(|msg| msg.id.as_str()));

    // Track which message is being edited and its current text
    let mut editing_message: Signal<Option<String>> = use_signal(|| None);
    let mut edit_text: Signal<String> = use_signal(String::new);
    // Why the last Save was refused, shown in the open form, which keeps
    // what was typed. Cleared by typing, and when a form opens.
    let mut edit_error: Signal<Option<String>> = use_signal(|| None);
    // @mention autocomplete state for the inline edit form (mirrors the
    // composer in message_input.rs). One signal suffices: at most one message
    // in this group is edited at a time.
    let edit_mention = use_signal(|| None as Option<mention::MentionAutocomplete>);

    // Mentionable members for the edit form's @ autocomplete: every member with
    // a (decrypted) nickname except self, sorted by name — the same shape the
    // composer receives, derived from `member_names` so no extra prop plumbing.
    // Built only while one of this group's messages is being edited: sorting
    // every member's name per group per render was a large share of opening a
    // big room.
    let edit_mention_members: Vec<(MemberId, String)> = if editing_message.read().is_none() {
        Vec::new()
    } else {
        let mut v: Vec<(MemberId, String)> = member_names
            .iter()
            // With no known identity there is no "yourself" to exclude, so the
            // list keeps every member. Over-inclusive, never wrong: excluding
            // an arbitrary member would silently make them unmentionable.
            .filter(|(id, _)| Some(**id) != self_member_id)
            // `display_nickname` never returns an empty string, so the old
            // is-empty filter became dead: the placeholder is what to exclude.
            .filter(|(_, name)| *name != crate::util::display_name::UNNAMED)
            .map(|(id, name)| (*id, name.clone()))
            .collect();
        v.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
        v
    };

    // Shared by every row's reply buttons, which build their preview on click.
    let preview_names = member_names.clone();

    // Watch for external edit requests (e.g. up-arrow in empty input)
    let message_ids: Vec<String> = group.messages.iter().map(|m| m.id.clone()).collect();
    use_effect(move || {
        let trigger = edit_trigger.read().clone();
        if let Some((trigger_id, trigger_text)) = trigger {
            if message_ids.contains(&trigger_id) {
                edit_text.set(trigger_text);
                edit_error.set(None);
                request_reveal(format!("edit-form-{trigger_id}"));
                editing_message.set(Some(trigger_id));
                edit_trigger.set(None);
            }
        }
    });

    // Your own name is the link colour; others' names underline on hover
    // (`.msg-author-name` in main.css) and keep the text colour, so a name
    // under the pointer never reads as yours.
    let name_colour = if is_self { "text-link" } else { "text-text" };
    let author_initials = avatar::initials(&group.author_name);
    let avatar_class = format!(
        "msg-avatar{}{}",
        if author_hue.is_some() {
            " msg-avatar-hued"
        } else {
            ""
        },
        if is_self { " msg-avatar-self" } else { "" },
    );
    let avatar_style = avatar::avatar_style(author_hue);
    let author_is_owner = group.author_id == owner_id;
    let author_id = group.author_id;
    let can_ban_newcomer = group.can_ban_newcomer;
    let open_author_info = move |_: MouseEvent| {
        crate::util::defer(move || {
            MEMBER_INFO_MODAL.with_mut(|signal| signal.member = Some(author_id));
        });
    };

    // The name as the header shows it, and the key of the group's first message, which every
    // row of the group shares for a copy across messages.
    let copy_author = tagged(&group.author_name, group.author_tag.as_deref());
    let copy_group = group
        .messages
        .first()
        .map(|m| m.id.clone())
        .unwrap_or_default();
    rsx! {
        div {
            {
                group.messages.into_iter().enumerate().map(move |(idx, msg)| {
                        let copy_author = copy_author.clone();
                        let copy_group = copy_group.clone();
                        let is_first = idx == 0;
                        let reply_strip_val = msg.reply_strip.clone();
                        let row_time = row_time_labels(&msg);
                        let copy_text = markdown::mentions_as_names(
                            &msg.content_text,
                            &member_names,
                            Some(&name_tags),
                        );
                        let (copy_quote_author, copy_quote_text) = match &msg.reply_strip {
                            ReplyStrip::NotAReply => (None, None),
                            ReplyStrip::Unavailable => {
                                (None, Some("Original message unavailable".to_string()))
                            }
                            ReplyStrip::Quote { author, preview, .. } => {
                                (Some(author.clone()), Some(preview.clone()))
                            }
                        };
                        // Below 48rem a tap on the row opens its sheet
                        // (`mobile_message_actions.rs`); a row being edited
                        // has the form instead.
                        let row_editing = editing_message.read().as_ref() == Some(&msg.id);
                        // Held while offline / failed to send: marked on the message row.
                        let held_state: Option<&'static str> = held
                            .ids
                            .contains(&msg.message_id)
                            .then_some(if held.not_sent { "failed" } else { "held" });
                        let press_row = msg.id.clone();
                        // Its reactions and who made them, once per render,
                        // as the chips show them.
                        let row_reactions = reactions_by_emoji(
                            &msg.reactions,
                            &msg.reaction_order,
                            self_member_id,
                            &member_names,
                            &impersonation,
                            owner_id,
                            &deputy_badges,
                            &name_tags,
                        );
                        // The reader's own reaction on it. No known identity
                        // means none is ours, so nothing is highlighted and
                        // the picker offers a fresh reaction rather than a
                        // toggle of someone else's.
                        let user_reaction: Option<String> =
                            row_reactions.iter().find(|r| r.mine).map(|r| r.emoji.clone());
                        // What the row, its + and its entry open the mobile
                        // sheet for.
                        let sheet_target = RowTarget {
                            row: msg.id.clone(),
                            message: msg.message_id.clone(),
                            own: is_self,
                            can_ban_newcomer,
                            current: user_reaction.clone(),
                            author_name: group.author_name.clone(),
                            accessible_snippet: msg.accessible_snippet.clone(),
                        };
                        let tap_target = sheet_target.clone();

                        rsx! {
                            // One row per message (`.msg-row` in main.css): the
                            // avatar gutter, then the content column.
                            div {
                                key: "{msg.id}",
                                id: "msg-{msg.id}",
                                // For `capture_reading_anchor`; unlike the
                                // group key, a message id never re-keys.
                                "data-anchor-key": "{msg.id}",
                                "data-testid": "message-row",
                                "data-message-self": "{is_self}",
                                "data-pending-state": held_state,
                                // For main.css: on a desktop with a mouse, a row with no
                                // reactions puts its controls at the end of its last line
                                // instead of on a footer line of their own.
                                "data-has-reactions": "{!msg.reactions.is_empty()}",
                                // What a copy across messages is built from
                                // (`copy_selection.rs`, freenet/river#1242).
                                "data-copy-group": "{copy_group}",
                                "data-copy-author": "{copy_author}",
                                "data-copy-time": "{row_time.shown}",
                                "data-copy-text": "{copy_text}",
                                "data-copy-quote-author": copy_quote_author,
                                "data-copy-quote-text": copy_quote_text,
                                class: "msg-row group",
                                onpointerdown: move |e: PointerEvent| {
                                    mobile_message_actions::note_row_press(&press_row, &e)
                                },
                                onpointercancel: move |e: PointerEvent| {
                                    mobile_message_actions::note_row_cancel(&e)
                                },
                                onclick: move |e: MouseEvent| {
                                    mobile_message_actions::row_clicked(
                                        reactions,
                                        &e,
                                        tap_target.clone(),
                                    );
                                },
                                div {
                                    class: "msg-gutter",
                                    if is_first {
                                        // Decorative for assistive tech: the name
                                        // button beside it is the accessible
                                        // control, so this is no tab stop either.
                                        // Its click opens the author's info, not
                                        // the row's sheet.
                                        div {
                                            "data-testid": "message-author-avatar",
                                            "data-row-actions": "exclude",
                                            "aria-hidden": "true",
                                            class: "{avatar_class}",
                                            style: avatar_style.clone(),
                                            onclick: open_author_info,
                                            "{author_initials}"
                                        }
                                    } else {
                                        time {
                                            "data-testid": "message-gutter-time",
                                            class: "msg-gutter-time",
                                            class: if row_time.clamped { "italic" },
                                            datetime: "{row_time.datetime}",
                                            title: "{row_time.title}",
                                            "{row_time.shown}"
                                        }
                                    }
                                }
                                div {
                                    "data-testid": "message-content",
                                    class: "msg-content relative min-w-0",
                                    if is_first {
                                        div {
                                            "data-testid": "message-group-header",
                                            class: "flex flex-wrap items-baseline gap-x-2 mb-0.5 leading-5",
                                            // A native button: Enter and Space fire
                                            // its click, so no key handler.
                                            button {
                                                r#type: "button",
                                                "data-testid": "message-author-name",
                                                class: "msg-author-name text-[15px] font-bold text-left min-w-0 [overflow-wrap:anywhere] cursor-pointer rounded-sm focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--color-link)] {name_colour}",
                                                title: "Member ID: {author_id}",
                                                onclick: open_author_info,
                                                "{group.author_name}"
                                            }
                                            // Member-ID tag when another member's name
                                            // looks the same (freenet/river#1213). Beside
                                            // the name, not in it, as in the member list.
                                            // The wrapper is a fixed 20px line box at the
                                            // top of the row, so the tag's smaller mono
                                            // face keeps the name's baseline without
                                            // growing the author line. Baseline-aligned,
                                            // it grew the line by up to 3px; without the
                                            // fixed height, a fallback mono font still
                                            // grew it by 0.6px on Android.
                                            if let Some(tag) = group.author_tag.as_deref() {
                                                span { class: "self-start h-5 leading-5",
                                                    {crate::components::members::member_id_tag("message-author-id-tag", &group.author_name, tag)}
                                                }
                                            }
                                            // Role tags. The owner tag reads the room's
                                            // owner id, the same fact as the member
                                            // list's crown and its tooltip.
                                            if author_is_owner {
                                                {name_tag("message-author-owner-tag", "Room Owner".to_string(), None, "Owner")}
                                            }
                                            // Deputy tag. Same visibility rule and the
                                            // same tooltip as the member-list row and the
                                            // member-info modal chip, so the three read
                                            // as one badge. The nickname above cannot
                                            // forge it: it is styled markup, and
                                            // nicknames are stripped of emoji by
                                            // `crate::util::display_name`.
                                            {group.author_badge.as_ref().map(|badge| name_tag("message-author-deputy-badge", badge.tooltip(), Some(SHIELD_ICON_PATH), "Deputy"))}
                                            // Newcomer tag: joined without an invitation, so
                                            // limited until a member sponsors them. For a reader
                                            // who can sponsor it is the one-click Sponsor control;
                                            // it stays mounted for every author so a pending
                                            // sponsorship keeps showing after the record lands
                                            // (freenet/river#1222).
                                            newcomer_sponsor::NewcomerMarker {
                                                testid: "message-newcomer-badge",
                                                room: None,
                                                id: group.author_id,
                                                name: crate::util::name_collision::tagged(&group.author_name, group.author_tag.as_deref()),
                                                mode: group.sponsor_mode,
                                                shown: group.is_newcomer,
                                            }
                                            // Impersonation warning, after the tags.
                                            // The tag and the warning are NOT mutually
                                            // exclusive — two deputies whose names
                                            // collide each carry a tag AND a warning —
                                            // so these really are two positions and
                                            // both can be filled at once. Do not
                                            // collapse them into one slot, and do not
                                            // suppress the warning when a tag is
                                            // present: a deputised sockpuppet carries a
                                            // genuine tag, and suppressing on it is the
                                            // exact immunity
                                            // `a_deputised_sockpuppet_cannot_suppress_its_own_warning`
                                            // denies.
                                            //
                                            // The nickname above cannot forge this glyph: U+26A0 is
                                            // inside the range `display_name::is_display_hidden`
                                            // strips, so it can never survive into a rendered
                                            // nickname. `the_warning_glyph_cannot_appear_in_a_nickname`
                                            // pins that. The label after it is decorative
                                            // for assistive tech: the glyph's own label
                                            // is the full tooltip.
                                            if let Some(warning) = group.author_impersonation.as_ref() {
                                                span { class: "self-center inline-flex items-center gap-1 text-xs font-medium text-warning-text",
                                                    {name_mark("message-author-impersonation-warning", "cursor-default", warning.tooltip(), crate::util::confusable::WARNING_GLYPH)}
                                                    span { "aria-hidden": "true", class: "cursor-default", title: warning.tooltip(), "Similar name" }
                                                }
                                            }
                                            if let Some(header_time) = header_time.as_ref() {
                                                time {
                                                    "data-testid": "message-header-time",
                                                    class: "text-xs text-text-muted cursor-default tabular-nums",
                                                    class: if header_time.clamped { "italic opacity-70" },
                                                    datetime: "{header_time.datetime}",
                                                    title: "{header_time.title}",
                                                    "{header_time.shown}"
                                                }
                                            }
                                        }
                                    }
                                    {
                                        let is_editing = editing_message.read().as_ref() == Some(&msg.id);
                                        let msg_id_for_save = msg.message_id.clone();
                                        let original_text = msg.content_text.clone();
                                        if is_editing {
                                            let save_msg_id = msg_id_for_save.clone();
                                            let save_original = original_text.clone();
                                            // Unique DOM id so the @mention caret math targets THIS
                                            // edit textarea (multiple groups can theoretically edit).
                                            let edit_id = format!("edit-msg-{}", msg.id);
                                            let pick_id = edit_id.clone();
                                            let kd_id = edit_id.clone();
                                            let input_id = edit_id.clone();
                                            let input_members = edit_mention_members.clone();
                                            rsx! {
                                                div {
                                                    class: "p-3 rounded-2xl bg-surface",
                                                    tabindex: "0",
                                                    id: "edit-form-{msg.id}",
                                                    // Bring the form into the history's view when it
                                                    // opens (#93), only as far as needed, once per
                                                    // opening (`reveal_once_in_history`).
                                                    onmounted: {
                                                        let form_id = format!("edit-form-{}", msg.id);
                                                        move |_| reveal_once_in_history(form_id.clone())
                                                    },
                                                    // Key bindings on the container (#94): Esc cancels from any
                                                    // descendant, and Enter from the textarea saves. The Cancel
                                                    // and Save buttons stop Enter propagation so native button
                                                    // activation handles Enter when a button has focus. The
                                                    // textarea's @mention handler calls stop_propagation when it
                                                    // consumes a key, so these never double-fire with mention
                                                    // navigation.
                                                    onkeydown: {
                                                        let msg_id = msg_id_for_save.clone();
                                                        let original = original_text.clone();
                                                        move |e: KeyboardEvent| {
                                                            if e.key() == Key::Escape {
                                                                crate::util::defer(move || {
                                                                    if let Ok(mut editing) = editing_message.try_write() {
                                                                        *editing = None;
                                                                    }
                                                                });
                                                            } else if e.key() == Key::Enter
                                                                && !e.modifiers().shift()
                                                                && !e.is_auto_repeating()
                                                            {
                                                                e.prevent_default();
                                                                let new_text = edit_text.read().clone();
                                                                // Encoded-size gate: keep the form open so the
                                                                // over-limit edit isn't silently discarded.
                                                                if RoomMessageBody::measure_edit(
                                                                    msg_id.clone(),
                                                                    &new_text,
                                                                    is_private,
                                                                ) > max_message_size
                                                                {
                                                                    return;
                                                                }
                                                                let msg_id = msg_id.clone();
                                                                let changed = !new_text.is_empty() && new_text != original;
                                                                let edit_payload = if changed {
                                                                    let Some(room) = CURRENT_ROOM.peek().owner_key else {
                                                                        return;
                                                                    };
                                                                    Some((room, msg_id, new_text))
                                                                } else {
                                                                    None
                                                                };
                                                                crate::util::defer(move || {
                                                                    save_edit_now(
                                                                        on_edit,
                                                                        editing_message,
                                                                        edit_error,
                                                                        edit_payload,
                                                                    );
                                                                });
                                                            }
                                                        }
                                                    },
                                                    // `relative` anchors the @mention autocomplete
                                                    // dropdown to the textarea; `onfocusout` sits on
                                                    // the wrapper so leaving either the textarea or a
                                                    // focused listbox option dismisses cleanly.
                                                    {
                                                        let edit_listbox_id = format!(
                                                            "{}-mention-listbox",
                                                            edit_id
                                                                .chars()
                                                                .map(|c| {
                                                                    if c.is_ascii_alphanumeric()
                                                                        || c == '-'
                                                                        || c == '_'
                                                                    {
                                                                        c
                                                                    } else {
                                                                        '-'
                                                                    }
                                                                })
                                                                .collect::<String>()
                                                        );
                                                        let edit_mention_state = edit_mention.read();
                                                        let edit_mention_open = edit_mention_state.is_some();
                                                        let edit_active_desc = mention::active_option_id(
                                                            &edit_listbox_id,
                                                            &edit_mention_state,
                                                        );
                                                        drop(edit_mention_state);
                                                        let focusout_input_id = edit_id.clone();
                                                        let focusout_listbox_id = edit_listbox_id.clone();
                                                        rsx! {
                                                            div {
                                                                class: "relative",
                                                                onfocusout: move |_| {
                                                                    mention::dismiss_mention_if_unfocused(
                                                                        focusout_input_id.clone(),
                                                                        focusout_listbox_id.clone(),
                                                                        edit_mention,
                                                                    );
                                                                },
                                                                // @mention autocomplete dropdown (floats above the textarea)
                                                                mention::MentionDropdown {
                                                                    input_id: edit_id.clone(),
                                                                    listbox_id: edit_listbox_id.clone(),
                                                                    mention: edit_mention,
                                                                    name_tags: name_tags.clone(),
                                                                    on_pick: move |i| mention::apply_mention_selection(
                                                                        pick_id.clone(),
                                                                        edit_text,
                                                                        edit_mention,
                                                                        i,
                                                                        || {},
                                                                    ),
                                                                }
                                                                textarea {
                                                                    id: "{edit_id}",
                                                                    role: "combobox",
                                                                    "aria-autocomplete": "list",
                                                                    "aria-haspopup": "listbox",
                                                                    "aria-expanded": if edit_mention_open { "true" } else { "false" },
                                                                    "aria-controls": if edit_mention_open { Some(edit_listbox_id) } else { None },
                                                                    "aria-activedescendant": edit_active_desc,
                                                                    "aria-label": "Edit message",
                                                                    class: "w-full min-h-[240px] p-2 rounded-lg text-sm resize-y focus:outline-none bg-bg text-text border border-border",
                                                                    value: "{edit_text}",
                                                                    // Focus without scrolling: a plain focus scrolls
                                                                    // every ancestor to the textarea (overflow-hidden
                                                                    // ones too); the form's reveal moves only the
                                                                    // history (`reveal_once_in_history`).
                                                                    onmounted: {
                                                                        let focus_id = edit_id.clone();
                                                                        move |_| {
                                                                            #[cfg(target_arch = "wasm32")]
                                                                            if let Some(el) = web_sys::window()
                                                                                .and_then(|w| w.document())
                                                                                .and_then(|d| d.get_element_by_id(&focus_id))
                                                                            {
                                                                                focus_without_scrolling(&el);
                                                                            }
                                                                            #[cfg(not(target_arch = "wasm32"))]
                                                                            let _ = &focus_id;
                                                                        }
                                                                    },
                                                                    oninput: move |e| {
                                                                        let value = e.value().to_string();
                                                                        edit_text.set(value.clone());
                                                                        if edit_error.peek().is_some() {
                                                                            edit_error.set(None);
                                                                        }
                                                                        // Detect / update the @mention autocomplete.
                                                                        mention::update_mention_from_input(
                                                                            &input_id, &value, &input_members, edit_mention,
                                                                        );
                                                                    },
                                                                    // @mention navigation (Arrow/Enter/Tab/Esc) takes
                                                                    // precedence while the dropdown is open. When it
                                                                    // consumes the key, stop_propagation keeps the
                                                                    // container's Esc-cancel / Enter-save (above) from
                                                                    // also firing for that same key. Non-mention keys
                                                                    // bubble up to the container handler unchanged.
                                                                    onkeydown: move |e: KeyboardEvent| {
                                                                        if mention::handle_mention_keydown(
                                                                            &kd_id, &e, edit_text, edit_mention, || {},
                                                                        ) {
                                                                            e.stop_propagation();
                                                                        }
                                                                    },
                                                                }
                                                            }
                                                        }
                                                    }
                                                    // Encoded-size gate for the edit action: same
                                                    // measure the contract enforces. Without it an
                                                    // over-limit edit is signed, sent, and silently
                                                    // pruned by the contract validation.
                                                    {
                                                        let encoded_bytes = RoomMessageBody::measure_edit(
                                                            msg_id_for_save.clone(),
                                                            &edit_text.read(),
                                                            is_private,
                                                        );
                                                        let over_limit = encoded_bytes > max_message_size;
                                                        // `/ 5 * 4` (not `* 4 / 5`): max_message_size is
                                                        // room-config-controlled and falls back to
                                                        // usize::MAX with no room, so multiply-first
                                                        // overflows.
                                                        let near_limit = encoded_bytes > max_message_size / 5 * 4;
                                                        rsx! {
                                                            if near_limit {
                                                                div {
                                                                    class: if over_limit {
                                                                        "text-xs text-right mt-1 pr-1 text-danger font-medium"
                                                                    } else {
                                                                        "text-xs text-right mt-1 pr-1 text-text-muted"
                                                                    },
                                                                    if over_limit {
                                                                        "Message too long \u{2014} {encoded_bytes}/{max_message_size} bytes"
                                                                    } else {
                                                                        "{encoded_bytes}/{max_message_size}"
                                                                    }
                                                                }
                                                            }
                                                            if let Some(reason) = edit_error.read().as_ref() {
                                                                div {
                                                                    "data-testid": "edit-save-error",
                                                                    role: "alert",
                                                                    class: "text-xs text-right mt-1 pr-1 text-danger [overflow-wrap:anywhere]",
                                                                    "Not saved: {reason}. Save to try again."
                                                                }
                                                            }
                                                            if let Some(warn) = newcomer_eviction
                                                                .as_deref()
                                                                .and_then(|ev| ev.edit_warning(&msg_id_for_save))
                                                            {
                                                                div {
                                                                    "data-testid": "edit-eviction-warning",
                                                                    class: "text-xs font-medium text-warning-text mt-1",
                                                                    "{warn}"
                                                                }
                                                            }
                                                            div { class: "flex justify-end gap-3 mt-3",
                                                                style: "overflow: visible;",
                                                                button {
                                                                    r#type: "button",
                                                                    "data-testid": "edit-cancel-button",
                                                                    class: "flex-shrink-0 px-3 py-1.5 text-xs rounded-lg font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                                                                    // Keep Enter on the Cancel button from bubbling to the
                                                                    // container's Enter-to-save handler.
                                                                    onkeydown: move |e: KeyboardEvent| {
                                                                        if e.key() == Key::Enter {
                                                                            e.stop_propagation();
                                                                        }
                                                                    },
                                                                    onclick: move |_| {
                                                                        crate::util::defer(move || {
                                                                            if let Ok(mut editing) = editing_message.try_write() {
                                                                                *editing = None;
                                                                            }
                                                                        })
                                                                    },
                                                                    "Cancel (Esc)"
                                                                }
                                                                // The dialogs' primary: raised neutral with a
                                                                // hairline, never a solid accent fill (white on
                                                                // the dark accent is 2.15:1).
                                                                button {
                                                                    r#type: "button",
                                                                    "data-testid": "edit-save-button",
                                                                    class: "flex-shrink-0 px-3 py-1.5 text-xs rounded-lg font-semibold bg-panel hover:bg-surface-hover border border-border-hover text-text transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                                                                    disabled: over_limit,
                                                                    onkeydown: move |e: KeyboardEvent| {
                                                                        if e.key() == Key::Enter {
                                                                            e.stop_propagation();
                                                                        }
                                                                    },
                                                                    title: if over_limit {
                                                                        format!("Edited message exceeds the {} byte limit", max_message_size)
                                                                    } else {
                                                                        String::new()
                                                                    },
                                                                    onclick: move |_| {
                                                                        let new_text = edit_text.read().clone();
                                                                        // Same guard as Enter-save: `disabled` should
                                                                        // make this unreachable when over, but a
                                                                        // render-lag click must keep the form open
                                                                        // rather than fall through to the silent
                                                                        // safety-net drop.
                                                                        if RoomMessageBody::measure_edit(
                                                                            save_msg_id.clone(),
                                                                            &new_text,
                                                                            is_private,
                                                                        ) > max_message_size
                                                                        {
                                                                            return;
                                                                        }
                                                                        let msg_id = save_msg_id.clone();
                                                                        let changed = !new_text.is_empty() && new_text != save_original;
                                                                        let edit_payload = if changed {
                                                                            let Some(room) = CURRENT_ROOM.peek().owner_key else {
                                                                                return;
                                                                            };
                                                                            Some((room, msg_id, new_text))
                                                                        } else {
                                                                            None
                                                                        };
                                                                        crate::util::defer(move || {
                                                                            save_edit_now(
                                                                                on_edit,
                                                                                editing_message,
                                                                                edit_error,
                                                                                edit_payload,
                                                                            );
                                                                        });
                                                                    },
                                                                    "Save (Enter)"
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        } else {
                                            let reply_strip_inner = reply_strip_val.clone();
                                            rsx! {
                                                // Reply-quote strip, above the body. Exactly one arm
                                                // renders, enforced by the type: an unverifiable quote
                                                // is `Unavailable`, which carries no author or preview
                                                // to render.
                                                {
                                                        match reply_strip_inner {
                                                            ReplyStrip::NotAReply => rsx! {},
                                                            // Deliberately inert, not a button, because
                                                            // there is no original message to jump to. It
                                                            // therefore carries its own class rather than
                                                            // `reply-strip`, the button's.
                                                            //
                                                            // The wording stays neutral: absence cannot
                                                            // distinguish a ban from an ordinary aged-out
                                                            // message, so claiming "banned" here would
                                                            // mislabel the common case.
                                                            ReplyStrip::Unavailable => rsx! {
                                                                div {
                                                                    "data-testid": "reply-strip-unavailable",
                                                                    class: "reply-strip-unavailable min-w-0 w-full max-w-[76ch] text-[13px] leading-[18px] mb-[3px] italic text-text-quote",
                                                                    // The arrow is decorative; the sentence
                                                                    // after it is what a screen reader needs.
                                                                    span { "aria-hidden": "true", class: "inline-block align-[-2px] mr-1.5 not-italic", {line_icon(REPLY_TARGET_ICON_PATH, 13)} }
                                                                    "Original message unavailable"
                                                                }
                                                            },
                                                            ReplyStrip::Quote { author, preview, target_id } => {
                                                                let target_row = format!("msg-{:?}", target_id.0);
                                                                // A native button: Enter and Space fire its
                                                                // click. Its name is the quote; the title
                                                                // says what it does. One line, cut with an
                                                                // ellipsis (`.reply-strip` in main.css).
                                                                rsx! {
                                                                    button {
                                                                        r#type: "button",
                                                                        "data-testid": "reply-strip",
                                                                        "data-reply-target": "{target_row}",
                                                                        class: "reply-strip block min-w-0 w-full max-w-[76ch] text-left text-[13px] leading-[18px] mb-[3px] rounded-sm cursor-pointer text-text-quote",
                                                                        title: "Jump to the original message",
                                                                        // DOM only (`reply_highlight.rs`): it
                                                                        // writes no signal, so needs no `defer`.
                                                                        onclick: move |_| reply_highlight::jump_to_reply_target(&target_row),
                                                                        span { class: "reply-strip-text",
                                                                            span { "aria-hidden": "true", class: "inline-block align-[-2px] mr-1.5", {line_icon(REPLY_TARGET_ICON_PATH, 13)} }
                                                                            span { class: "font-bold text-text-secondary mr-1", "{author}" }
                                                                            " "
                                                                            span { "{preview}" }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                // Message body, with "(edited)" after it. `[overflow-wrap:anywhere]`
                                                // breaks a long URL only where it would overflow the column.
                                                div {
                                                    "data-testid": "message-body",
                                                    class: if held_state.is_some() {
                                                        "msg-body text-[15px] leading-[22px] text-text-muted max-w-[76ch]"
                                                    } else {
                                                        "msg-body text-[15px] leading-[22px] text-text-message max-w-[76ch]"
                                                    },
                                                    div {
                                                        class: "prose prose-sm dark:prose-invert max-w-none [overflow-wrap:anywhere]",
                                                        dangerous_inner_html: "{msg.content_html}"
                                                    }
                                                    if msg.edited {
                                                        span { class: "text-xs ml-2 text-text-muted", "(edited)" }
                                                    }
                                                    // Held back from the network: "Sending" while it
                                                    // will go out by itself, "Not sent" when it will not.
                                                    if let Some(state) = held_state {
                                                        span {
                                                            "data-testid": "held-message-status",
                                                            role: "status",
                                                            class: if state == "failed" { "text-xs ml-2 text-danger" } else { "text-xs ml-2 text-text-muted" },
                                                            if state == "failed" { "Not sent" } else { "Sending" }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    // The footer: the reaction chips and React, then Reply,
                                    // and Edit and Delete on your own (`.msg-footer` in
                                    // main.css). Its line is kept whether or not the
                                    // controls show, except on a desktop with a mouse when
                                    // the message has no reactions: there the controls sit
                                    // at the end of its last line instead (main.css,
                                    // "Controls at the end of the last line"). Their handlers
                                    // are this group's, and
                                    // Conversation's stable `use_callback`s (#830).
                                    {
                                        // `msg.id` is the row's DOM id suffix (`msg-{id}`);
                                        // `msg.message_id` is the signed message's id.
                                        let row_id_for_chips = msg.id.clone();
                                        let msg_id_react = msg.message_id.clone();
                                        // A row being edited has the form's own buttons.
                                        let show_actions = !row_editing;
                                        let msg_id_str_for_edit = msg.id.clone();
                                        let msg_id_for_delete = msg.message_id.clone();
                                        let msg_id_for_reply = msg.message_id.clone();
                                        let current_text = msg.content_text.clone();
                                        // Built on click, not per render: it parses the
                                        // message's markdown.
                                        let reply_preview_source = msg.content_text.clone();
                                        let reply_preview_names = preview_names.clone();
                                        let reply_author_name = group.author_name.clone();
                                        let reply_author_tag = group.author_tag.clone();
                                        // The author's name with their member-ID tag, so
                                        // a screen reader and the ban dialog tell two
                                        // members sharing a name apart (#1213).
                                        let shown_author =
                                            tagged(&group.author_name, group.author_tag.as_deref());
                                        let ban_author_name = shown_author.clone();
                                        let reply_aria_label = message_action_label(
                                            "Reply",
                                            "to",
                                            &shown_author,
                                            &msg.accessible_snippet,
                                        );
                                        let ban_aria_label = ban_newcomer_label(&shown_author);
                                        let edit_aria_label = own_message_action_label(
                                            "Edit message",
                                            &msg.accessible_snippet,
                                        );
                                        let delete_aria_label = own_message_action_label(
                                            "Delete message",
                                            &msg.accessible_snippet,
                                        );

                                        let invoker_target = sheet_target.clone();
                                        let chip_bar_warning: Option<&'static str> = newcomer_eviction
                                            .as_deref()
                                            .and_then(|ev| {
                                                ev.chip_bar_warning(
                                                    user_reaction.is_some(),
                                                    row_reactions.iter().map(|r| r.mine),
                                                )
                                            });

                                        rsx! {
                                            div {
                                                "data-testid": "message-footer",
                                                class: "msg-footer",
                                            div {
                                                "data-testid": "message-reaction-row",
                                                // The chips, which react with their emoji, then
                                                // React: the message's one way into the picker
                                                // or the sheet. Taps here (a chip, its reactor
                                                // list and that list's backdrop, React) never
                                                // open the row's sheet.
                                                class: "msg-reaction-row",
                                                "data-row-actions": "exclude",
                                                {
                                                    row_reactions.iter().map(|reaction| {
                                                        let emoji = &reaction.emoji;
                                                        let count = reaction.reactors.len();
                                                        let is_user_reaction = reaction.mine;
                                                        let emoji_for_click = emoji.clone();
                                                        let msg_id_for_click = msg_id_react.clone();
                                                        let names_str = reaction
                                                            .reactors
                                                            .iter()
                                                            .map(|reactor| reactor.name.as_str())
                                                            .collect::<Vec<_>>()
                                                            .join(", ");
                                                        let base_tooltip = if is_user_reaction {
                                                            format!("{names_str} (click to remove)")
                                                        } else {
                                                            names_str
                                                        };
                                                        let has_existing_reaction = user_reaction.is_some();
                                                        let tooltip = match newcomer_eviction.as_deref().and_then(|ev| {
                                                            ev.reaction_warning(
                                                                has_existing_reaction,
                                                                is_user_reaction,
                                                            )
                                                        }) {
                                                            Some(warn) => format!("{base_tooltip}. {warn}"),
                                                            None => base_tooltip,
                                                        };
                                                        let remove_title = newcomer_eviction
                                                            .as_deref()
                                                            .and_then(|ev| ev.reaction_warning(true, true));
                                                        let owners_key = format!("{row_id_for_chips}:{emoji}");
                                                        let (
                                                            owners_open,
                                                            owners_above,
                                                            owners_align_right,
                                                            owners_max_h,
                                                            owners_max_w,
                                                        ) = {
                                                            let open = open_reaction_owners.read();
                                                            let mine = open.as_ref().filter(|popup| popup.key == owners_key);
                                                            (
                                                                mine.is_some(),
                                                                mine.is_some_and(|popup| popup.above),
                                                                mine.is_some_and(|popup| popup.align_right),
                                                                mine.map(|popup| popup.max_h).unwrap_or(REACTION_OWNERS_POPOVER_HEIGHT_PX),
                                                                mine.map(|popup| popup.max_w).unwrap_or(240.0),
                                                            )
                                                        };
                                                        let msg_id_for_remove = msg_id_for_click.clone();
                                                        let emoji_for_remove = emoji_for_click.clone();
                                                        let owners_key_for_click = owners_key.clone();
                                                        let owners_key_for_key = owners_key.clone();
                                                        let owners_key_for_press = owners_key.clone();
                                                        let row_id_for_click = row_id_for_chips.clone();
                                                        let row_id_for_owners_key = row_id_for_chips.clone();
                                                        let chip_id = reaction_chip_id(&owners_key);
                                                        let chip_id_for_click = chip_id.clone();
                                                        let chip_id_for_key = chip_id.clone();
                                                        let chip_id_for_hold = chip_id.clone();
                                                        let row_id_for_hold = row_id_for_chips.clone();
                                                        let chip_hold_down = chip_hold.clone();
                                                        let chip_hold_up = chip_hold.clone();
                                                        let chip_hold_leave = chip_hold.clone();
                                                        let chip_hold_menu = chip_hold.clone();
                                                        let chip_hold_cancel = chip_hold.clone();
                                                        let chip_hold_click = chip_hold.clone();
                                                        let chip_hold_backdrop = chip_hold.clone();
                                                        let owners_key_for_backdrop = owners_key.clone();
                                                        let owners_dialog_id = reaction_owners_dialog_id(&owners_key);

                                                        rsx! {
                                                            div {
                                                                key: "{emoji}",
                                                                class: format!(
                                                                    "relative inline-flex items-center {}",
                                                                    if owners_open { "z-[60]" } else { "" }
                                                                ),
                                                                if owners_open {
                                                                    div {
                                                                        class: "fixed inset-0 z-40",
                                                                        onclick: move |_| {
                                                                            // The finger whose hold opened the list
                                                                            // lifts over this backdrop: not a dismissal.
                                                                            if chip_hold_backdrop.borrow_mut().take_release(&owners_key_for_backdrop) {
                                                                                return;
                                                                            }
                                                                            crate::util::defer(move || { crate::util::try_set(open_reaction_owners, None); });
                                                                        },
                                                                    }
                                                                    div {
                                                                        id: "{owners_dialog_id}",
                                                                        "data-testid": "reaction-owners",
                                                                        role: "dialog",
                                                                        tabindex: "-1",
                                                                        "aria-label": "Who reacted",
                                                                        class: format!(
                                                                            "absolute z-50 w-max min-w-[8rem] overflow-y-auto bg-panel rounded-lg shadow-lg border border-border py-1 flex flex-col {} {}",
                                                                            if owners_above { "bottom-full mb-1" } else { "top-full mt-1" },
                                                                            if owners_align_right { "right-0" } else { "left-0" }
                                                                        ),
                                                                        style: format!("max-height: {owners_max_h}px; max-width: {owners_max_w}px"),
                                                                        onclick: move |e: MouseEvent| e.stop_propagation(),
                                                                        onkeydown: move |e: KeyboardEvent| {
                                                                            if e.key() == Key::Escape {
                                                                                e.prevent_default();
                                                                                crate::util::defer(move || { crate::util::try_set(open_reaction_owners, None); });
                                                                            }
                                                                        },
                                                                        if is_user_reaction {
                                                                            button {
                                                                                "data-testid": "reaction-remove",
                                                                                title: remove_title,
                                                                                class: "px-3 py-2 text-sm text-left text-danger hover:bg-error-bg",
                                                                                onclick: move |_| {
                                                                                    let id = msg_id_for_remove.clone();
                                                                                    let emoji = emoji_for_remove.clone();
                                                                                    crate::util::defer(move || {
                                                                                        if mounted() {
                                                                                            on_react.call((id, emoji));
                                                                                        }
                                                                                        crate::util::try_set(open_reaction_owners, None);
                                                                                    });
                                                                                },
                                                                                "Remove"
                                                                            }
                                                                            if let Some(warn) = remove_title {
                                                                                p {
                                                                                    "data-testid": "reaction-owners-eviction-warning",
                                                                                    class: "px-3 py-1 text-xs font-medium text-warning-text whitespace-normal",
                                                                                    "{warn}"
                                                                                }
                                                                            }
                                                                        }
                                                                        {reaction.reactors.iter().enumerate().map(|(index, reactor)| {
                                                                            rsx! {
                                                                                div {
                                                                                    key: "{index}",
                                                                                    class: "flex items-baseline gap-1 px-3 py-1.5 text-sm text-text text-left",
                                                                                    span {
                                                                                        "data-testid": "reaction-owner",
                                                                                        class: "[overflow-wrap:anywhere]",
                                                                                        "{reactor.name}"
                                                                                    }
                                                                                    {reactor_marks(reactor)}
                                                                                }
                                                                            }
                                                                        })}
                                                                    }
                                                                }
                                                                button {
                                                                    r#type: "button",
                                                                    id: "{chip_id}",
                                                                    "data-testid": "reaction-chip",
                                                                    "data-emoji": "{emoji}",
                                                                    // A toggle: a press reacts with this emoji.
                                                                    "aria-pressed": if is_user_reaction { "true" } else { "false" },
                                                                    // Only while its list is open: the row's band
                                                                    // keys on it (main.css).
                                                                    "aria-expanded": owners_open.then_some("true"),
                                                                    // A pill; your own reaction is the link
                                                                    // colour on the soft accent, like a mention.
                                                                    class: format!(
                                                                        "reaction-chip inline-flex items-center gap-1 h-6 px-2 rounded-full border text-[13px] font-bold cursor-pointer select-none [-webkit-touch-callout:none] {}",
                                                                        if is_user_reaction {
                                                                            "border-[color-mix(in_srgb,var(--color-link)_50%,transparent)] bg-accent-soft text-link"
                                                                        } else {
                                                                            "border-border bg-rail text-text-secondary"
                                                                        }
                                                                    ),
                                                                    title: "{tooltip}",
                                                                    onpointerdown: move |e: PointerEvent| {
                                                                        let pointer_type = e.data().pointer_type();
                                                                        let started = chip_hold_down.borrow_mut().press(
                                                                            &owners_key_for_press,
                                                                            &pointer_type,
                                                                        );
                                                                        let Some(generation) = started else {
                                                                            return;
                                                                        };
                                                                        let hold = chip_hold_down.clone();
                                                                        let row = row_id_for_hold.clone();
                                                                        // The chip this press is on, not whichever
                                                                        // has its id later.
                                                                        let chip = web_sys::window()
                                                                            .and_then(|w| w.document())
                                                                            .and_then(|d| d.get_element_by_id(&chip_id_for_hold));
                                                                        crate::util::safe_spawn_local(async move {
                                                                            crate::util::sleep(crate::util::millis(CHIP_HOLD_MS)).await;
                                                                            // Gone, or its group remounted under the
                                                                            // finger: no hold.
                                                                            let Some(chip) = chip.filter(|chip| chip.is_connected()) else {
                                                                                return;
                                                                            };
                                                                            let fired = hold.borrow_mut().fire(generation);
                                                                            let Some(key) = fired else {
                                                                                return;
                                                                            };
                                                                            let (x, y) = centre_of(&chip);
                                                                            let popover = reaction_owners_popover_at(key, row, x, y);
                                                                            // Bound the swallow of this hold's lift.
                                                                            let stale = hold.clone();
                                                                            crate::util::safe_spawn_local(async move {
                                                                                crate::util::sleep(crate::util::millis(CHIP_HOLD_STALE_MS)).await;
                                                                                stale.borrow_mut().expire(generation);
                                                                            });
                                                                            crate::util::defer(move || {
                                                                                reactions.open_owner_list(open_reaction_owners, popover)
                                                                            });
                                                                        });
                                                                    },
                                                                    onpointerup: move |_| {
                                                                        let Some(generation) = chip_hold_up.borrow_mut().lift() else {
                                                                            return;
                                                                        };
                                                                        let hold = chip_hold_up.clone();
                                                                        crate::util::safe_spawn_local(async move {
                                                                            crate::util::sleep(crate::util::millis(CHIP_HOLD_RELEASE_MS)).await;
                                                                            hold.borrow_mut().expire(generation);
                                                                        });
                                                                    },
                                                                    oncontextmenu: move |e: MouseEvent| {
                                                                        if chip_hold_menu.borrow().suppress_context_menu() {
                                                                            e.prevent_default();
                                                                        }
                                                                    },
                                                                    onpointerleave: move |_| chip_hold_leave.borrow_mut().cancel(),
                                                                    onpointercancel: move |_| {
                                                                        // A scroll that starts on the chip ends here.
                                                                        chip_hold_cancel.borrow_mut().abort();
                                                                    },
                                                                    onclick: move |e: MouseEvent| {
                                                                        // The lift of the hold that opened the list is
                                                                        // not a press.
                                                                        if chip_hold_click.borrow_mut().take_release(&owners_key_for_click) {
                                                                            return;
                                                                        }
                                                                        // The reader's chip with no one else on it
                                                                        // leaves with the reaction. Focus it holds from
                                                                        // a key press stays on the message's reaction
                                                                        // line; a pointer press's leaves with the chip.
                                                                        if is_user_reaction && count == 1
                                                                            && !reaction_focus::click_is_pointer_press(&e)
                                                                            && reaction_focus::element_has_focus(&chip_id_for_click)
                                                                        {
                                                                            reaction_focus::focus_reaction_line(&row_id_for_click, Some(chip_id_for_click.as_str()));
                                                                        }
                                                                        let id = msg_id_for_click.clone();
                                                                        let emoji = emoji_for_click.clone();
                                                                        crate::util::defer(move || if mounted() { on_react.call((id, emoji)) });
                                                                    },
                                                                    onkeydown: move |e: KeyboardEvent| {
                                                                        let key = e.key();
                                                                        // A held Enter repeats, and each repeat would
                                                                        // click the chip that took focus when the reader's
                                                                        // own chip left with its reaction: no click.
                                                                        if key == Key::Enter && e.is_auto_repeating() {
                                                                            e.prevent_default();
                                                                            return;
                                                                        }
                                                                        if key == Key::Escape {
                                                                            // Only this chip's own list: an Escape
                                                                            // with none open is left to close the
                                                                            // reaction picker.
                                                                            if owners_open {
                                                                                e.prevent_default();
                                                                                crate::util::defer(move || { crate::util::try_set(open_reaction_owners, None); });
                                                                            }
                                                                            return;
                                                                        }
                                                                        // A button answers Enter and Space with a click,
                                                                        // which reacts, as a press does: neither is
                                                                        // handled here. With Shift they open the
                                                                        // list instead: a key press has no hover
                                                                        // title to say who reacted.
                                                                        let space = matches!(&key, Key::Character(c) if c == " ");
                                                                        if key != Key::Enter && !space {
                                                                            return;
                                                                        }
                                                                        if !e.modifiers().shift() {
                                                                            return;
                                                                        }
                                                                        // No click for this key press, so it does not
                                                                        // react as well: a button clicks for Enter or
                                                                        // Space only when their keydown is not
                                                                        // prevented (Chromium, Firefox and WebKit,
                                                                        // checked 2026-11-17).
                                                                        e.prevent_default();
                                                                        let (x, y) = element_centre(&chip_id_for_key).unwrap_or((0.0, 0.0));
                                                                        let popover = reaction_owners_popover_at(
                                                                            owners_key_for_key.clone(),
                                                                            row_id_for_owners_key.clone(),
                                                                            x,
                                                                            y,
                                                                        );
                                                                        crate::util::defer(move || {
                                                                            reactions.open_owner_list(open_reaction_owners, popover)
                                                                        });
                                                                    },
                                                                    span { class: "text-[15px] leading-none", "{emoji}" }
                                                                    span { "data-testid": "reaction-chip-count", class: "tabular-nums", "{count}" }
                                                                }
                                                            }
                                                        }
                                                    })
                                                }
                                                if show_actions {
                                                    ReactionInvoker {
                                                        surfaces: reactions,
                                                        target: invoker_target,
                                                    }
                                                }
                                            }
                                            if show_actions {
                                                // Below 48rem the cluster is hidden: a tap on the
                                                // row opens its sheet, and this hidden button is
                                                // the keyboard's way in.
                                                MobileActionsEntry {
                                                    surfaces: reactions,
                                                    target: sheet_target,
                                                }
                                                // Reply, Edit and Delete: one unit, which wraps
                                                // onto its own line when it does not fit.
                                                div {
                                                    "data-testid": "message-action-cluster",
                                                    class: "msg-action-cluster",
                                                    button {
                                                        r#type: "button",
                                                        "data-testid": "message-reply-button",
                                                        class: "msg-action",
                                                        title: "Reply",
                                                        "aria-label": "{reply_aria_label}",
                                                        onclick: move |_| {
                                                            let Some(room) = CURRENT_ROOM.peek().owner_key else {
                                                                return;
                                                            };
                                                            let ctx = ReplyContext {
                                                                message_id: msg_id_for_reply.clone(),
                                                                author_name: reply_author_name.clone(),
                                                                author_tag: reply_author_tag.clone(),
                                                                content_preview: reply_preview(
                                                                    &reply_preview_source,
                                                                    &reply_preview_names,
                                                                ),
                                                            };
                                                            crate::util::defer(move || if mounted() { on_reply.call((room, ctx)) });
                                                        },
                                                        {line_icon(REPLY_ICON_PATH, 18)}
                                                    }
                                                    if can_ban_newcomer {
                                                        button {
                                                            r#type: "button",
                                                            "data-testid": "message-ban-newcomer-button",
                                                            class: "msg-action",
                                                            title: "Ban newcomer",
                                                            "aria-label": "{ban_aria_label}",
                                                            onclick: move |_| {
                                                                if let Some(room) = CURRENT_ROOM.peek().owner_key {
                                                                    newcomer_ban::request_ban(
                                                                        room,
                                                                        author_id,
                                                                        ban_author_name.clone(),
                                                                    );
                                                                }
                                                            },
                                                            {line_icon(BAN_ICON_PATH, 17)}
                                                        }
                                                    }
                                                    if is_self {
                                                        button {
                                                            r#type: "button",
                                                            "data-testid": "message-edit-button",
                                                            class: "msg-action",
                                                            title: "Edit message",
                                                            "aria-label": "{edit_aria_label}",
                                                            onclick: move |_| {
                                                                let (t, id) = (current_text.clone(), msg_id_str_for_edit.clone());
                                                                crate::util::defer(move || {
                                                                    if let Ok(mut text) = edit_text.try_write() {
                                                                        *text = t;
                                                                    }
                                                                    if let Ok(mut err) = edit_error.try_write() {
                                                                        *err = None;
                                                                    }
                                                                    request_reveal(format!("edit-form-{id}"));
                                                                    if let Ok(mut editing) = editing_message.try_write() {
                                                                        *editing = Some(id);
                                                                    }
                                                                });
                                                            },
                                                            {line_icon(EDIT_ICON_PATH, 17)}
                                                        }
                                                        button {
                                                            r#type: "button",
                                                            "data-testid": "message-delete-button",
                                                            class: "msg-action",
                                                            title: "Delete message",
                                                            "aria-label": "{delete_aria_label}",
                                                            onclick: move |_| {
                                                                let id = msg_id_for_delete.clone();
                                                                crate::util::defer(move || if mounted() { on_request_delete.call(id) });
                                                            },
                                                            {line_icon(DELETE_ICON_PATH, 17)}
                                                        }
                                                    }
                                                }
                                            }
                                            }
                                            if let Some(warn) = chip_bar_warning {
                                                p {
                                                    "data-testid": "reaction-chips-eviction-warning",
                                                    class: "msg-chip-eviction-warning text-[11px] font-medium text-warning-text",
                                                    "{warn}"
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// freenet/river#821: a deleted message is hidden, not erased. Its bytes
    /// stay in the room state, so the dialog must not promise otherwise.
    #[test]
    fn the_delete_dialog_does_not_promise_erasure() {
        assert!(!DELETE_MESSAGE_WARNING.contains("permanently"));
        assert!(!DELETE_MESSAGE_WARNING.contains("  "));
        assert!(DELETE_MESSAGE_WARNING.contains("hidden for everyone"));
        assert!(DELETE_MESSAGE_WARNING.contains("stays in the room's data"));
        let prod = crate::util::source_scan::production_only(include_str!("conversation.rs"));
        assert!(!prod.contains("permanently deleted"));
        assert!(prod.contains("{DELETE_MESSAGE_WARNING}"));
    }

    #[test]
    fn chip_context_menu_is_suppressed_for_a_finger_or_pen_press_only() {
        let mut hold = ChipHold::default();
        assert!(!hold.suppress_context_menu());
        hold.press("a", "touch");
        assert!(hold.suppress_context_menu());
        hold.press("a", "mouse");
        assert!(
            !hold.suppress_context_menu(),
            "a right-click keeps its menu"
        );
    }

    #[test]
    fn chip_hold_cancelled_by_the_browser_after_firing_swallows_nothing() {
        let mut hold = ChipHold::default();
        let generation = hold.press("a", "touch").unwrap();
        hold.fire(generation);
        hold.abort();
        assert!(
            !hold.take_release("a"),
            "a later tap on the backdrop closes"
        );
    }

    #[test]
    fn chip_hold_that_fired_and_never_lifted_expires() {
        let mut hold = ChipHold::default();
        let generation = hold.press("a", "touch").unwrap();
        hold.fire(generation);
        hold.expire(generation);
        assert!(!hold.take_release("a"));
    }

    #[test]
    fn chip_hold_times_a_finger_or_pen_only() {
        let mut hold = ChipHold::default();
        assert!(hold.press("a", "touch").is_some());
        assert!(hold.press("a", "pen").is_some());
        assert!(hold.press("a", "mouse").is_none());
    }

    #[test]
    fn chip_hold_that_fires_swallows_its_own_release_once() {
        let mut hold = ChipHold::default();
        let generation = hold.press("a", "touch").unwrap();
        assert_eq!(hold.fire(generation), Some("a".to_string()));
        assert!(hold.take_release("a"));
        assert!(!hold.take_release("a"), "only once");
    }

    #[test]
    fn chip_hold_release_belongs_to_the_held_chip_only() {
        let mut hold = ChipHold::default();
        let generation = hold.press("a", "touch").unwrap();
        hold.fire(generation);
        assert!(!hold.take_release("b"));
    }

    #[test]
    fn chip_hold_ended_early_never_fires() {
        let mut hold = ChipHold::default();
        let generation = hold.press("a", "touch").unwrap();
        hold.cancel();
        assert_eq!(hold.fire(generation), None);
        assert!(!hold.take_release("a"), "its click is a press");
    }

    #[test]
    fn chip_hold_timer_of_an_earlier_press_does_not_fire_a_later_one() {
        let mut hold = ChipHold::default();
        let first = hold.press("a", "touch").unwrap();
        hold.cancel();
        let second = hold.press("a", "touch").unwrap();
        assert_eq!(hold.fire(first), None);
        assert_eq!(hold.fire(second), Some("a".to_string()));
    }

    #[test]
    fn message_action_labels_disambiguate_author_and_snippet() {
        assert_eq!(
            message_action_label("Reply", "to", "Alice", "hello world"),
            "Reply to Alice: hello world"
        );
        assert_eq!(
            message_action_label("Reply", "to", "Alice", ""),
            "Reply to Alice"
        );
        assert_eq!(
            message_action_label("React", "to", " ", "hello"),
            "React: hello"
        );
        assert_eq!(message_action_label("Reply", "to", "", ""), "Reply");
        assert_eq!(
            own_message_action_label("Edit message", "draft"),
            "Edit message: draft"
        );
        assert_eq!(
            own_message_action_label("Delete message", ""),
            "Delete message"
        );
        assert_eq!(ban_newcomer_label("Mallory"), "Ban newcomer Mallory");
        assert_eq!(ban_newcomer_label("  "), "Ban newcomer");
    }

    #[test]
    fn chip_hold_release_expires_when_no_click_follows_the_lift() {
        let mut hold = ChipHold::default();
        let generation = hold.press("a", "touch").unwrap();
        hold.fire(generation);
        let lifted = hold.lift().expect("a fired hold's lift is timed");
        hold.expire(lifted);
        assert!(!hold.take_release("a"), "a later click is a press");
    }

    #[test]
    fn chip_hold_lift_of_a_plain_tap_is_not_timed() {
        let mut hold = ChipHold::default();
        hold.press("a", "touch").unwrap();
        assert_eq!(hold.lift(), None);
        assert_eq!(hold.fire(1), None, "the lift ended the press");
    }

    #[test]
    fn chip_hold_expiry_of_an_earlier_hold_leaves_a_later_one() {
        let mut hold = ChipHold::default();
        let first = hold.press("a", "touch").unwrap();
        hold.fire(first);
        let lifted = hold.lift().unwrap();
        assert!(hold.take_release("a"));
        let second = hold.press("a", "touch").unwrap();
        hold.fire(second);
        hold.expire(lifted);
        assert!(
            hold.take_release("a"),
            "the second hold's release still counts"
        );
    }

    #[test]
    fn chip_hold_a_new_press_forgets_an_unclaimed_release() {
        let mut hold = ChipHold::default();
        let generation = hold.press("a", "touch").unwrap();
        hold.fire(generation);
        hold.press("a", "mouse");
        assert!(!hold.take_release("a"));
    }

    /// A popover is revealed on the first mount after it opens, never on a
    /// re-mount, and another popover's mount does not use up the request.
    #[test]
    fn a_reveal_is_taken_once_per_opening() {
        request_reveal("edit-form-a".into());
        assert!(!take_reveal("edit-form-b"), "another element's mount");
        assert!(take_reveal("edit-form-a"), "the first mount");
        assert!(!take_reveal("edit-form-a"), "a re-mount");
        request_reveal("edit-form-a".into());
        assert!(take_reveal("edit-form-a"), "a new opening");
    }

    /// The reveal scrolls only as far as needed, and never past the top.
    #[test]
    fn reveal_shift_is_the_least_move() {
        // In view: nothing.
        assert_eq!(reveal_shift(200.0, 300.0, 100.0, 700.0, 8.0), 0);
        // Below the fold: just enough to show the bottom with the margin.
        assert_eq!(reveal_shift(650.0, 790.0, 100.0, 700.0, 8.0), 98);
        // Wholly below: the same rule.
        assert_eq!(reveal_shift(900.0, 1040.0, 100.0, 700.0, 8.0), 348);
        // Taller than the view: its top stays in view.
        assert_eq!(reveal_shift(400.0, 1400.0, 100.0, 700.0, 8.0), 292);
        // Above the view: up, to show the top.
        assert_eq!(reveal_shift(40.0, 180.0, 100.0, 700.0, 8.0), -68);
    }

    /// The popover side rule at its edges: a scrollport from 100 to 700,
    /// a 140px popover.
    #[test]
    fn popover_placement_edges() {
        let place = |top: f64, bottom: f64| placement_within(100.0, 700.0, top, bottom, 140.0);
        // Fits below: below, whatever the room above.
        assert_eq!(place(500.0, 520.0), (false, 164.0));
        // Exactly fits below (140px to the scrollport's foot): below.
        assert_eq!(place(540.0, 560.0), (false, 124.0));
        // One pixel short of fitting below, more room above: above.
        assert_eq!(place(541.0, 561.0), (true, 425.0));
        // Fits neither side: the roomier one, its max height the space less 16.
        let short = |top: f64, bottom: f64| placement_within(100.0, 300.0, top, bottom, 140.0);
        assert_eq!(short(180.0, 200.0), (false, 84.0));
        assert_eq!(short(230.0, 250.0), (true, 114.0));
        // Equal room either side, neither enough: below.
        assert_eq!(short(190.0, 210.0), (false, 74.0));
        // The anchor below the scrollport (a tall message's foot): above,
        // with the whole view to use.
        assert_eq!(place(900.0, 920.0), (true, 784.0));
        // Above it: below.
        assert_eq!(place(20.0, 40.0), (false, 644.0));
        // No room at all: the max height never drops below 1px.
        assert_eq!(
            placement_within(100.0, 100.0, 100.0, 100.0, 140.0),
            (false, 1.0)
        );
    }

    #[test]
    fn a_join_notice_names_at_most_two_members() {
        let names = |n: usize| (0..n).map(|i| format!("M{i}")).collect::<Vec<_>>();
        assert_eq!(
            event_summary_parts(&names(1)),
            (names(1), " joined".to_string())
        );
        assert_eq!(
            event_summary_parts(&names(2)),
            (names(2), " joined".to_string())
        );
        assert_eq!(
            event_summary_parts(&names(3)),
            (vec![], "3 people joined".to_string())
        );
        assert_eq!(join_names_list(&names(3)), "M0, M1, M2");
    }

    /// The @mention pickers and name lookup offer the owner and present
    /// members, not identities held only as ban evidence.
    #[test]
    fn present_member_infos_leaves_out_evidence_only_records() {
        use ed25519_dalek::SigningKey;
        use river_core::room_state::member::{AuthorizedMember, Member};
        use river_core::room_state::member_info::MemberInfo;
        let owner = SigningKey::from_bytes(&[1u8; 32]);
        let present = SigningKey::from_bytes(&[2u8; 32]);
        let removed = SigningKey::from_bytes(&[3u8; 32]);
        let owner_id = MemberId::from(&owner.verifying_key());
        let record = |sk: &SigningKey| {
            AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: sk.verifying_key(),
                },
                &owner,
            )
        };
        let info = |sk: &SigningKey| {
            AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(MemberId::from(&sk.verifying_key()), 1, "n".into()),
                sk,
            )
        };
        let mut state = river_core::room_state::ChatRoomStateV1::default();
        state.configuration.configuration.owner_member_id = owner_id;
        state.members.members.push(record(&present));
        state.ban_evidence.members.push(record(&removed));
        state.member_info.member_info = vec![info(&owner), info(&present), info(&removed)];
        let mut ids: Vec<MemberId> = present_member_infos(&state)
            .iter()
            .map(|i| i.member_info.member_id)
            .collect();
        ids.sort();
        let mut expected = vec![owner_id, MemberId::from(&present.verifying_key())];
        expected.sort();
        assert_eq!(ids, expected);
    }

    /// Both @mention name sources read `present_member_infos`, not the raw
    /// `member_info` vector.
    #[test]
    fn mention_name_sources_read_present_member_infos() {
        let src = include_str!("conversation.rs");
        for needle in [
            "let mut mention_members: Vec<(MemberId, String)> =\n                                    present_member_infos(&room_data.room_state)",
            "let member_names: HashMap<MemberId, String> = present_member_infos(room_state)",
        ] {
            assert!(src.contains(needle), "missing: {needle}");
        }
    }

    /// Source-grep pin: the message-action handlers must LOOK UP the open
    /// room's data when they run, never CAPTURE it.
    ///
    /// Dioxus clones an event-handler closure once per rendered row, and
    /// `RoomData` owns `ChatRoomStateV1` by value — no `Rc` — so a captured
    /// snapshot is a deep copy of every retained message, member and signature.
    /// Capturing it in two handlers made the conversation's resident memory
    /// O(messages × state_size): profiling the live "Off Topic" room
    /// (1133 messages, 136 members) on 2026-07-26 measured 343 KB per room-state
    /// clone and a 1.65 GB WASM heap, which the WASM allocator never returns to
    /// the OS. The capture is a one-line change to re-introduce and costs
    /// nothing observable on a small room, which is exactly why it needs a pin.
    #[test]
    fn message_action_handlers_do_not_capture_room_data() {
        let source = include_str!("conversation.rs");
        // Same cut as the pins below — see `author_deputy_badge_uses_the_shared_helper`
        // for why it must be this needle and not a bare `#[cfg(test)]`.
        let prod = &source[..source
            .find("#[cfg(test)]\nmod tests {")
            .expect("conversation.rs should have a `#[cfg(test)] mod tests` block")];
        // Compare whitespace-stripped so a future rustfmt run that re-wraps the
        // capture across lines cannot silently disarm the pin.
        let squashed: String = prod.chars().filter(|c| !c.is_whitespace()).collect();

        // Split so the needle cannot match its own text via `include_str!`.
        let capture = concat!("letcurrent_room_data=", "current_room_data.clone();");
        assert!(
            !squashed.contains(capture),
            "a handler closure captures `current_room_data` by value. Dioxus \
             clones these closures once per rendered message row, so this deep- \
             copies the entire room state per message (~343 KB × rows). Look the \
             room up at interaction time with `current_room_data_snapshot()` \
             instead."
        );

        // The definitions plus one call per handler (react / delete via
        // `current_room_data_snapshot()`, edit via `room_data_snapshot(`).
        assert!(
            squashed.matches("current_room_data_snapshot()").count() >= 3
                && squashed.matches("room_data_snapshot(").count() >= 3,
            "the react/delete/edit handlers must each resolve the room \
             through `current_room_data_snapshot()` or `room_data_snapshot(...)` at interaction time"
        );
    }

    /// Source-grep pin (freenet/river#512): nothing may be awaited between the
    /// user acting on a message and that message entering the outbox.
    ///
    /// Messages are signed by the chat delegate, which usually answers in a
    /// millisecond but sometimes takes seconds (delegate requests queue behind
    /// contract WASM on the node). The composer shows a send, and the history
    /// an edit, a delete or a reaction, from the outbox meanwhile, so the
    /// outbox insert is the write the user sees, and every suspension point
    /// before it is dead air.
    ///
    /// It is also invisible in development: with `--features no-sync` the
    /// delegate request fails instantly. `pending-send.spec.ts` holds signing
    /// open through a test hook; this pin covers the wiring of all four ways
    /// in: the composer's send, and an edit, a delete and a reaction.
    ///
    /// It pins the private-room seal check with it (freenet/river#984): a
    /// body is sealed only under a secret `sealing_secret` has checked
    /// against the version this device last sealed under in the room, and an
    /// action is checked, sealed and inserted in one synchronous call, so
    /// nothing can raise that version in between.
    #[test]
    fn nothing_is_awaited_between_acting_on_a_message_and_it_entering_the_outbox() {
        let source = include_str!("conversation.rs");
        // Same cut as the pins around it — see
        // `author_deputy_badge_uses_the_shared_helper` for why it must be this
        // needle and not a bare `#[cfg(test)]`.
        let prod = &source[..source
            .find("#[cfg(test)]\nmod tests {")
            .expect("conversation.rs should have a `#[cfg(test)] mod tests` block")];
        // Drop whole-line comments, so prose about awaiting cannot satisfy the
        // search. Deliberately NOT `split_once("//")`, which would also cut a
        // line at a `//` inside a string literal and could hide a real
        // trailing `.await`.
        let code: String = prod
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        // Whitespace-stripped so a rustfmt re-wrap cannot silently disarm it.
        let squashed: String = code.chars().filter(|c| !c.is_whitespace()).collect();

        // `squashed[start..end]`: from `from` to the first `to` after it.
        let region = |from: &str, to: &str| -> &str {
            let start = squashed.find(from).unwrap_or_else(|| {
                panic!(
                    "conversation.rs no longer has `{from}` — re-anchor this \
                     pin on whatever replaced it, do not delete it"
                )
            });
            let end = squashed[start..]
                .find(to)
                .map(|i| start + i)
                .unwrap_or_else(|| {
                    panic!(
                        "`{from}` no longer reaches `{to}` — re-anchor this pin, do not delete it"
                    )
                });
            &squashed[start..end]
        };
        let assert_nothing_awaited_or_signed = |from: &str, region: &str| {
            assert!(
                !region.contains(".await"),
                "`{from}` awaits something before its message enters the \
                 outbox, so the user waits with nothing on screen for as long \
                 as that future takes (freenet/river#512)"
            );
            // Signing belongs after the insert, in `outbox_commit`.
            assert!(
                !region.contains("sign_message") && !region.contains(".sign("),
                "`{from}` signs before the outbox insert"
            );
        };
        // The outbox insert is a global signal write: it must run in
        // `defer`'s clean execution context, not on the event handler's
        // stack. So the last `defer` before `region`'s end must still be open
        // there.
        let assert_ends_inside_defer = |from: &str, region: &str| {
            let opened = region
                .rfind("crate::util::defer(move||{")
                .unwrap_or_else(|| {
                    panic!("`{from}`'s outbox insert must be inside `crate::util::defer`")
                });
            assert!(
                !region[opened..].contains("});"),
                "`{from}`'s outbox insert is after its `defer` closed, so it \
                 runs on the event handler's stack"
            );
        };

        // The two functions that insert: the composer's send, and every
        // action.
        let send = region("fnqueue_message(", "outbox_commit::submit_now(");
        assert_nothing_awaited_or_signed("fnqueue_message(", send);
        assert_ends_inside_defer("fnqueue_message(", send);
        let action = region("fnsubmit_action_now(", "outbox_commit::submit_now(");
        assert_nothing_awaited_or_signed("fnsubmit_action_now(", action);
        // One time for both messages of a reaction swap would let the room keep
        // the wrong one.
        assert!(
            action.contains("unsigned_messages_at(") && !action.contains("unsigned_message_at("),
            "`submit_action_now` does not stamp an action's messages in order"
        );
        assert_eq!(
            squashed.matches("outbox_commit::submit_now(").count(),
            2,
            "a new path puts messages in the outbox: add it to this pin"
        );

        // Both seal only under a checked secret.
        let send_check = send
            .find("sealing_secret(")
            .expect("a send's secret is checked against the room's sealed version");
        assert!(
            send_check < send.find(".seal(").expect("a private send is sealed"),
            "a send is sealed before its secret is checked"
        );
        let action_check = action
            .find("sealing_secret(")
            .expect("an action's secret is checked against the room's sealed version");
        assert!(
            action_check < action.find("action_body(").expect("an action is sealed"),
            "an action is sealed before its secret is checked"
        );
        // An action's check, seal and insert are one synchronous call: a
        // `defer` between them would let another queued action raise the
        // room's sealed version after the check.
        assert!(
            !action.contains("defer("),
            "`submit_action_now` defers between checking the secret and the outbox insert"
        );
        // Nothing else seals: one seal in the composer's path, one for actions.
        assert_eq!(
            squashed.matches("action_body(").count(),
            2,
            "an action body is built outside `submit_action_now`: its secret is unchecked"
        );
        assert_eq!(
            squashed.matches(".seal(").count(),
            2,
            "a body is sealed outside `queue_message` and `action_body`: its secret is unchecked"
        );

        // The three ways to an action. A reaction and a delete call
        // `submit_action_now` from their own `defer`.
        for handler in ["lethandle_toggle_reaction={", "lethandle_delete_message={"] {
            let before = region(handler, "submit_action_now(");
            assert_nothing_awaited_or_signed(handler, before);
            assert_ends_inside_defer(handler, before);
        }
        // An edit calls it synchronously from `edit_message_now`, which only
        // the edit form's Save reaches (`on_edit`, in `save_edit_now`), from
        // the `defer` of each of its two triggers, Enter and the button.
        let edit = region("fnedit_message_now(", "submit_action_now(");
        assert_nothing_awaited_or_signed("fnedit_message_now(", edit);
        assert!(
            !edit.contains("defer("),
            "`edit_message_now` defers, so its caller cannot tell a queued edit from a refused one"
        );
        assert_eq!(
            squashed.matches("submit_action_now(").count(),
            4,
            "`submit_action_now` and its three callers: add a new one to this pin"
        );
        assert_eq!(
            squashed.matches("edit_message_now(").count(),
            2,
            "`edit_message_now` is called from somewhere other than `on_group_edit`"
        );
        assert_eq!(
            squashed.matches("on_edit.call(").count(),
            1,
            "an edit is queued from somewhere other than `save_edit_now`"
        );
        assert_eq!(
            squashed
                .matches("crate::util::defer(move||{save_edit_now(")
                .count(),
            2,
            "Enter and Save each call `save_edit_now` first thing in their `defer`"
        );
        assert_eq!(
            squashed.matches("save_edit_now(").count(),
            3,
            "`save_edit_now` is called outside those two `defer`s"
        );
        // An own send goes to the end when the room admits it, not on Enter:
        // the render that shows it takes the note `commit_ready_now` leaves,
        // before the range resolves, so a held reader gets the latest range.
        let body = &squashed[squashed.find("pubfnConversation()->Element{").unwrap()..];
        let take = body
            .find("outbox_commit::take_own_send_committed(")
            .expect("the render takes the own-send note");
        let resolve = body
            .find("resolve_rendered_range(")
            .expect("the render resolves its range");
        assert!(
            take < resolve,
            "the own send's request must come before the range resolves"
        );
        assert!(
            body[take..resolve].contains("reader_position.request_end("),
            "an admitted own send requests the end"
        );
    }

    /// Source-grep pin (freenet/river#509): the no-room screen must branch on
    /// the SHARED room-list display state.
    ///
    /// Below 768px the rooms rail is `display:none` rather than unmounted and
    /// the default mobile view is Chat, so for the whole load window this panel
    /// is the only thing a phone user can see. Rendering the Welcome copy
    /// unconditionally told a mid-load user they had no rooms, and hid a FAILED
    /// load — and its Retry button — behind advice to create one.
    ///
    /// The states themselves are covered by `room_list_display_state`'s unit
    /// tests and by `rooms-loading-state.spec.ts`; what this pins is the
    /// WIRING, which is what #397 left undone: it added the states to the rail
    /// and never touched `app.rs` or this file, so `ROOMS_LOAD_STATE` had
    /// exactly one consumer in the whole UI.
    #[test]
    fn the_no_room_screen_branches_on_the_shared_load_state() {
        let source = include_str!("conversation.rs");
        let prod = &source[..source
            .find("#[cfg(test)]\nmod tests {")
            .expect("conversation.rs should have a `#[cfg(test)] mod tests` block")];
        let code: String = prod
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let squashed: String = code.chars().filter(|c| !c.is_whitespace()).collect();

        assert!(
            squashed.contains("current_room_list_display()"),
            "the no-room screen must read the shared room-list display state, \
             not render the Welcome copy unconditionally — that is what mobile \
             showed a user mid-load (freenet/river#509)"
        );
        for (arm, testid) in [
            ("Loading", "conversation-rooms-loading"),
            ("Migrating", "conversation-rooms-migrating"),
            ("LoadFailed", "conversation-rooms-error"),
        ] {
            assert!(
                squashed.contains(&format!("RoomListDisplay::{arm}=>")),
                "the no-room screen must handle `RoomListDisplay::{arm}`"
            );
            assert!(
                squashed.contains(&format!("\"data-testid\":\"{testid}\"")),
                "the {arm} arm must render its `{testid}` element"
            );
        }
        assert!(
            squashed.contains("retry_rooms_load()"),
            "the failed arm must offer Retry — a stalled load is otherwise \
             pixel-identical to an empty account, and the advice on screen is \
             to create a room"
        );
        // The invite link and the connection pill must reach EVERY arm, which
        // is what `NoRoomFooter` is for. The pill in particular is the only
        // thing on screen that can explain an unbounded `Loading`: a node that
        // never connects never runs `begin_load_attempt`, so the 60s backstop
        // is never armed either.
        assert_eq!(
            squashed.matches("NoRoomFooter{}").count()
                + squashed.matches("NoRoomFooter{more:true}").count(),
            4,
            "every arm of the no-room screen must render `NoRoomFooter` — the \
             invite link and the connection pill are useful in all of them, and \
             the pill is what makes 'Check your connection' actionable"
        );
        assert!(
            squashed.contains("fnNoRoomFooter("),
            "the shared footer must exist as one component, so the arms cannot \
             drift on what it contains"
        );
        assert!(
            !squashed.contains("RoomListDisplay::List=>rsx!{}"),
            "the conversation panel must not copy the rail's empty `List` arm; \
             it renders the Welcome screen for List"
        );
    }

    #[test]
    fn a_join_folding_into_the_trailing_summary_raises_the_newest_key() {
        let summary = |last_time_ms: i64, seed: &[u8]| {
            DisplayItem::Event(EventSummary {
                names: vec!["Ann".into()],
                id: "summary".into(),
                last_time: DateTime::from_timestamp_millis(last_time_ms).unwrap(),
                last_sent_ms: last_time_ms,
                last_message_id: MessageId(freenet_scaffold::util::fast_hash(seed)),
            })
        };
        let before = newest_key(&[summary(1_000, b"join-1")]);
        // The same summary item, now holding a second join.
        let after = newest_key(&[summary(2_000, b"join-2")]);
        assert!(is_arrival(before.as_ref(), after.as_ref(), false));
        assert_eq!(newest_key(&[]), None);
    }

    /// Source-grep pin: the history must render through the window. Rendering
    /// `groups` directly is the regression this guards — it is a one-token edit
    /// away, it looks harmless, and it costs nothing measurable until someone
    /// opens a room with a thousand messages in it.
    #[test]
    fn the_history_renders_through_the_window() {
        // The render, and the range resolution in `history_scroll.rs`.
        let squashed: String = [
            ("conversation.rs", include_str!("conversation.rs")),
            (
                "history_scroll.rs",
                include_str!("conversation/history_scroll.rs"),
            ),
        ]
        .into_iter()
        .flat_map(|(file, source)| {
            source[..source
                .find("#[cfg(test)]\nmod tests {")
                .unwrap_or_else(|| panic!("{file} should have a `#[cfg(test)] mod tests` block"))]
                .chars()
        })
        .filter(|c| !c.is_whitespace())
        .collect();

        assert!(
            squashed.contains("resolve_rendered_range(groups,requested_window,")
                && squashed.contains("HistoryWindow::resolve_held(groups.len(),requested_window,"),
            "the history must slice its display items through `HistoryWindow`"
        );
        assert!(
            squashed.contains("relocate_window(groups.len(),a,"),
            "the anchor must be re-located by IDENTITY (head key, then spare \
             keys) before resolving — a positional anchor slides the head in \
             content space whenever an at-cap room prunes a message (#505 \
             blocker 1)"
        );
        assert!(
            squashed.contains("*reader.window_anchor.borrow_mut()=Some(WindowAnchor{"),
            "the render must write the resolved head's identity back so the \
             NEXT render grows instead of sliding (#501)"
        );
        assert!(
            squashed
                .contains("reader.window_rendered.set(history_window.end-history_window.start);"),
            "the render must record the RENDERED size — the backfill growth \
             step grows from it, or paging dead-ends after arrivals (#505 \
             blocker 2)"
        );
        assert!(
            squashed.contains("*n=grown_window(*n,reader_position.window_rendered.get())"),
            "the backfill sentinel must grow through `grown_window`, from the \
             rendered size (#505 blocker 2)"
        );
        assert!(
            squashed.contains("groups[history_window.start..history_window.end].to_vec()"),
            "the render must clone only the windowed tail — cloning all groups \
             re-introduces the per-render cost the window exists to avoid"
        );
        assert!(
            squashed.contains(concat!("id:\"top-backfill", "-sentinel\"")),
            "the backfill sentinel must be rendered, or a reader can never see \
             messages older than the initial window"
        );
        // Anchored on needles unique to the ROOM-SWITCH reset. The obvious
        // needle — `window_items.set(INITIAL_WINDOW_ITEMS)` — also matches
        // the bottom-settle trim, so deleting the room reset would have
        // false-passed against it (#505).
        assert!(
            squashed.contains(
                "prev_render_room.set(Some(room));*reader_position.window_anchor.borrow_mut()=None;"
            ),
            "the windowing Cells must reset inline in the render on a room \
             switch — the effect-based reset runs one render too late, so \
             the new room's first frame would render at the old room's depth"
        );
        assert!(
            squashed
                .contains("prev_windowed_room.set(room);window_items.set(INITIAL_WINDOW_ITEMS);"),
            "the requested window signal must reset when the reader opens \
             another room"
        );
    }

    /// Source-grep pin, mirroring `member_info_modal`'s: the conversation's
    /// author line must take BOTH the shield's visibility and its tooltip from
    /// the shared `DeputyBadge` machinery, never a private copy of the
    /// viewer-relevance rule. Three surfaces show this shield (author line,
    /// member-list row, member-info modal); freenet/river#451 is what happens
    /// when two of them drift.
    #[test]
    fn author_deputy_badge_uses_the_shared_helper() {
        let source = include_str!("conversation.rs");
        // Cut at THIS test module specifically, by a needle that cannot match
        // itself (it contains an escaped newline in the source, not a literal
        // one). Neither `find("#[cfg(test)]")` nor `rfind` works here: the
        // first lands on the `clear_message_html_cache` helper above and hides
        // most of the file, and the last lands on whichever test module was
        // appended most recently — freenet/river#471 added one, which silently
        // made every assertion below self-satisfying because the needles were
        // then inside the scanned text.
        let prod = &source[..source
            .find("#[cfg(test)]\nmod tests {")
            .expect("conversation.rs should have a `#[cfg(test)] mod tests` block")];

        assert!(
            prod.contains("message-author-deputy-badge"),
            "the conversation must render the 🛡 author badge"
        );
        assert!(
            prod.contains("deputy_badges_for_viewer"),
            "author-badge visibility must come from the shared \
             `deputy_badges_for_viewer` map"
        );
        assert!(
            prod.contains("badge.tooltip()"),
            "the author badge's tooltip must come from `DeputyBadge::tooltip` \
             so the wording cannot drift between surfaces"
        );
    }

    /// Nicknames reach the author line through `display_nickname`, so an emoji
    /// nickname cannot render a second, fake shield beside the real one. The
    /// crate-wide render-path scan lives in `crate::util::display_name`; this
    /// is the conversation-local statement of the same requirement.
    #[test]
    fn author_names_are_stripped_of_badge_glyphs() {
        use crate::util::display_name::sanitize_display_name;
        for spoof in ["Mallory 🛡", "Mallory 👑", "Mallory \u{1F6E1}\u{FE0F}"] {
            assert_eq!(sanitize_display_name(spoof), "Mallory");
        }
    }

    // -----------------------------------------------------------------
    // Issue freenet/river#284 regression coverage:
    //
    // A newly-invited member of a private room briefly has NO local
    // secrets — the chat-delegate hasn't published the owner's back-
    // fill ciphertext yet (or it's mid-flight). The previous
    // diagnostic placeholder "[Encrypted message - secret vN not
    // available (have: [])]" was alarming and looked like data loss.
    // Replace it with a calm, plain-language explanation that this is
    // expected and will resolve in a few seconds. Once any secret
    // arrives the decryption branch fires and the placeholder
    // disappears.
    //
    // The "we have SOME secrets but not THIS version" case is left as
    // a less-alarming neutral diagnostic — that's the rotated-past
    // case rather than the sync-window case, and it deserves a
    // different message than the joiner's UX.
    // -----------------------------------------------------------------

    fn private_msg_body(secret_version: u32) -> river_core::room_state::message::RoomMessageBody {
        // Hand-construct a Private body — we don't actually decrypt in
        // these tests, just exercise the placeholder-selection branch.
        river_core::room_state::message::RoomMessageBody::Private {
            content_type: river_core::room_state::content::CONTENT_TYPE_TEXT,
            content_version: river_core::room_state::content::TEXT_CONTENT_VERSION,
            ciphertext: vec![0u8; 32],
            nonce: [0u8; 12],
            secret_version,
        }
    }

    /// Issue #284: empty-secrets-map case (joiner sync window) renders
    /// the friendly "Decrypting messages" message, not the
    /// diagnostic placeholder that exposes raw `(have: [])` internals.
    #[test]
    fn decrypt_placeholder_for_empty_secrets_is_friendly() {
        let body = private_msg_body(1);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();
        let rendered = decrypt_message_content(&body, &secrets);
        assert!(
            rendered.contains("Decrypting messages"),
            "empty-secrets-map (sync window) must render the friendly \
             explanation, got: {rendered}"
        );
        assert!(
            !rendered.contains("(have: ["),
            "the alarming diagnostic dump must NOT appear in the sync-window \
             placeholder, got: {rendered}"
        );
    }

    /// Issue #284: when we have SOME secrets but not the one this
    /// message was encrypted under, render a neutral placeholder.
    /// This is the rotated-past case, not the sync-window case — the
    /// user has decrypted other messages successfully, so the friendly
    /// "your invitation is still arriving" copy would be wrong here.
    #[test]
    fn decrypt_placeholder_for_missing_version_is_neutral_not_alarming() {
        let body = private_msg_body(5);
        // We have version 1 and 2 but not 5 (the one needed).
        let mut secrets: HashMap<u32, [u8; 32]> = HashMap::new();
        secrets.insert(1, [0u8; 32]);
        secrets.insert(2, [0u8; 32]);
        let rendered = decrypt_message_content(&body, &secrets);
        assert!(
            !rendered.contains("Decrypting messages"),
            "joiner-friendly copy must not surface when secrets ARE \
             populated (this is the rotated-past case, not sync-window), \
             got: {rendered}"
        );
        assert!(
            !rendered.contains("(have: ["),
            "the alarming diagnostic dump must not appear in any \
             placeholder branch, got: {rendered}"
        );
        // We DO want to surface the version number for diagnostics — it
        // helps both the user and the developer triage rotation issues.
        assert!(
            rendered.contains("v5"),
            "the rotated-past placeholder should surface the missing \
             version number, got: {rendered}"
        );
    }
}

/// Tests for [`resolve_reply_strip`] — the rule that a reply's quoted
/// snapshot is rendered only when it can be re-read from live room state.
///
/// These target the helper rather than `group_messages` because it is the unit
/// under test; `group_messages` itself is now callable outside a Dioxus runtime
/// and is covered by `group_messages_clock_tests`. The render side (which arm
/// of [`ReplyStrip`] produces what markup) is covered by
/// `ui/tests/message-layout.spec.ts`.
#[cfg(test)]
mod resolve_reply_strip_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::content::{TextContentV1, CONTENT_TYPE_TEXT, TEXT_CONTENT_VERSION};
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use std::time::{Duration, SystemTime};

    fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn member_id_of(sk: &SigningKey) -> MemberId {
        MemberId::from(&sk.verifying_key())
    }

    fn authored(
        owner: MemberId,
        sk: &SigningKey,
        content: RoomMessageBody,
        at_secs: u64,
    ) -> AuthorizedMessageV1 {
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner,
                author: member_id_of(sk),
                time: (SystemTime::UNIX_EPOCH + Duration::from_secs(at_secs)).into(),
                content,
            },
            sk,
        )
    }

    fn state(messages: Vec<AuthorizedMessageV1>) -> MessagesV1 {
        MessagesV1 {
            messages,
            actions_state: Default::default(),
        }
    }

    /// Public `member_info` naming `sk`'s member, as an unencrypted room has.
    fn named(sk: &SigningKey, nickname: &str) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new(
            MemberInfo::new_public(member_id_of(sk), 1, nickname.to_string()),
            sk,
        )
    }

    fn info(entries: Vec<AuthorizedMemberInfo>) -> MemberInfoV1 {
        MemberInfoV1 {
            member_info: entries,
        }
    }

    fn resolve(
        reply: &AuthorizedMessageV1,
        messages: &MessagesV1,
        member_info: &MemberInfoV1,
    ) -> ReplyStrip {
        resolve_reply_strip(
            &reply.message.content,
            messages,
            member_info,
            &HashMap::new(),
            &HashMap::new(),
        )
    }

    /// Destructure a `Quote`, failing loudly with the actual variant otherwise.
    fn expect_quote(strip: ReplyStrip) -> (String, String) {
        match strip {
            ReplyStrip::Quote {
                author, preview, ..
            } => (author, preview),
            other => panic!("expected a rendered quote, got {other:?}"),
        }
    }

    /// The quote's author label is the target author's CURRENT nickname, so it
    /// goes through the same sanitiser as the message header above it. Without
    /// this, `Alice 🛡` would paint a shield into the reply strip — one line
    /// under the real author line and its real badge.
    ///
    /// This covers the LIVE path. `extract_reply_context`'s own sanitisation of
    /// the sender-written snapshot name is defence in depth: both of its
    /// callers now discard that field.
    #[test]
    fn quote_author_label_is_sanitised() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let quoted = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("morning".to_string()),
            10,
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "morning!".to_string(),
                quoted.id(),
                "whatever the sender claims".to_string(),
                "morning".to_string(),
            ),
            20,
        );
        let member_info = info(vec![named(&alice_sk, "Alice \u{1F6E1}")]);

        let (author, preview) = expect_quote(resolve(
            &reply,
            &state(vec![quoted, reply.clone()]),
            &member_info,
        ));
        assert_eq!(author, "Alice", "quote author kept a badge glyph");
        assert_eq!(preview, "morning");
    }

    const ABUSE: &str = "you are all worthless, buy my coin at scam.example";

    /// Build the abuse/reply pair the ban scenario uses: an abusive message and
    /// somebody quoting it, with the quote snapshotting the abusive text.
    fn abuse_and_reply(
        owner: MemberId,
        abuser_sk: &SigningKey,
        replier_sk: &SigningKey,
    ) -> (AuthorizedMessageV1, AuthorizedMessageV1) {
        let abusive = authored(
            owner,
            abuser_sk,
            RoomMessageBody::public(ABUSE.to_string()),
            10,
        );
        let reply = authored(
            owner,
            replier_sk,
            RoomMessageBody::reply(
                "please stop".to_string(),
                abusive.id(),
                "Abuser".to_string(),
                ABUSE.to_string(),
            ),
            20,
        );
        (abusive, reply)
    }

    /// The motivating case. Banning a member makes `post_apply_cleanup` purge
    /// their messages, so the only surviving copy of their text is the snapshot
    /// embedded in everyone's replies. That copy must not be rendered.
    #[test]
    fn banned_authors_quoted_text_is_not_rendered() {
        let owner_sk = signing_key(1);
        let abuser_sk = signing_key(2);
        let replier_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);
        let (abusive, reply) = abuse_and_reply(owner, &abuser_sk, &replier_sk);
        let member_info = info(vec![named(&abuser_sk, "Abuser")]);

        // Before the ban the abusive message is present, so the quote renders.
        // Pins that the assertion below is about the purge, not a dead fixture.
        let before = resolve(&reply, &state(vec![abusive, reply.clone()]), &member_info);
        assert_eq!(expect_quote(before).1, ABUSE);

        // After the ban the contract has purged the abuser's message — and
        // their `member_info` record with it.
        let after = resolve(&reply, &state(vec![reply.clone()]), &info(vec![]));
        assert_eq!(
            after,
            ReplyStrip::Unavailable,
            "a banned member's text must not survive in the quote, and the \
             attribution must be dropped with it — 'Abuser: [removed]' still \
             attributes the quoted content to them"
        );
    }

    /// Deliberate trade-off, pinned so it is not "fixed" by accident: a target
    /// that merely aged out of the bounded `recent_messages` window is hidden
    /// exactly like a purged one. Nothing distinguishes the two — the snapshot
    /// carries no `MemberId`, `MessageId` is a hash of the signature, and a
    /// banned member leaves no nickname anywhere in state to match a name
    /// against. This is why the placeholder wording must stay neutral and never
    /// claim "banned".
    #[test]
    fn quote_of_aged_out_message_is_also_hidden() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let old = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("ancient history".to_string()),
            1,
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "agreed".to_string(),
                old.id(),
                "Alice".to_string(),
                "ancient history".to_string(),
            ),
            2,
        );
        // `old` has since scrolled out of the window; other, newer messages
        // remain, so this is a window effect rather than an empty room. Alice
        // is still very much a member.
        let survivor = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("something newer".to_string()),
            3,
        );

        let ctx = resolve(
            &reply,
            &state(vec![reply.clone(), survivor]),
            &info(vec![named(&alice_sk, "Alice")]),
        );
        assert_eq!(ctx, ReplyStrip::Unavailable);
    }

    /// An ordinary reply to a message that is still present renders the quote,
    /// reading the CURRENT text and the CURRENT nickname so edits and renames
    /// both propagate.
    #[test]
    fn quote_shows_current_text_and_current_nickname_of_present_target() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let original = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("original wording".to_string()),
            10,
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "good point".to_string(),
                original.id(),
                // Stale snapshot: Alice's nickname at the time of the reply.
                "Alice (old nick)".to_string(),
                "original wording".to_string(),
            ),
            20,
        );

        let mut messages = state(vec![original.clone(), reply.clone()]);
        messages
            .actions_state
            .edited_content
            .insert(original.id(), "edited wording".to_string());

        // Alice has since renamed herself.
        let ctx = resolve(&reply, &messages, &info(vec![named(&alice_sk, "Alice")]));
        assert_eq!(
            ctx,
            ReplyStrip::Quote {
                author: "Alice".to_string(),
                preview: "edited wording".to_string(),
                target_id: original.id(),
            },
            "the quote must track edits and renames, and keep the target id so \
             scroll-to-original still works"
        );
    }

    /// Duplicate `member_info` records are legal until `post_apply_cleanup`
    /// dedups them. The quote must pick the same CANONICAL record the message
    /// header picks, or one member is labelled two different ways on screen.
    #[test]
    fn quote_author_uses_the_canonical_member_info_record() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let original = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("hello".to_string()),
            10,
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "hi".to_string(),
                original.id(),
                "Alice".to_string(),
                "hello".to_string(),
            ),
            20,
        );

        // Two records for Alice; the higher version is canonical.
        let canonical = AuthorizedMemberInfo::new(
            MemberInfo::new_public(member_id_of(&alice_sk), 2, "Alice v2".to_string()),
            &alice_sk,
        );
        let stale = AuthorizedMemberInfo::new(
            MemberInfo::new_public(member_id_of(&alice_sk), 1, "Alice v1".to_string()),
            &alice_sk,
        );

        // BOTH orderings. A single ordering only pins one of the two ways this
        // regresses, while looking deliberate: `[canonical, stale]` catches a
        // last-wins `.collect()` into a map but a first-match `.find()` sails
        // through it, and `[stale, canonical]` catches the reverse. Only
        // `canonical()`'s rank comparison satisfies both.
        for (order, member_info) in [
            (
                "canonical first",
                info(vec![canonical.clone(), stale.clone()]),
            ),
            ("stale first", info(vec![stale, canonical])),
        ] {
            let (author, _) = expect_quote(resolve(
                &reply,
                &state(vec![original.clone(), reply.clone()]),
                &member_info,
            ));
            assert_eq!(
                author, "Alice v2",
                "must match `member_info.canonical()`, which is what the \
                 message header uses ({order})"
            );
        }
    }

    /// Deleting a message removes its text from the room; quotes of it included.
    #[test]
    fn quote_of_deleted_message_is_hidden() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let original = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("regrettable message".to_string()),
            10,
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "hmm".to_string(),
                original.id(),
                "Alice".to_string(),
                "regrettable message".to_string(),
            ),
            20,
        );

        // A soft delete leaves the message in `messages` but marks it deleted.
        let mut messages = state(vec![original.clone(), reply.clone()]);
        messages.actions_state.deleted.insert(original.id());

        let ctx = resolve(&reply, &messages, &info(vec![named(&alice_sk, "Alice")]));
        assert_eq!(ctx, ReplyStrip::Unavailable);
    }

    /// The snapshot is written and signed by the REPLIER and validated by
    /// nothing, so it can name an author who did not write the target and quote
    /// text the target never contained. Both halves must come from the target.
    #[test]
    fn forged_snapshot_is_ignored_in_favour_of_the_real_target() {
        let owner_sk = signing_key(1);
        let carol_sk = signing_key(2);
        let forger_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let real = authored(
            owner,
            &carol_sk,
            RoomMessageBody::public("what Carol actually said".to_string()),
            10,
        );
        let forged = authored(
            owner,
            &forger_sk,
            RoomMessageBody::reply(
                "see, Alice said it".to_string(),
                real.id(),
                "Alice".to_string(),
                "something Alice never said".to_string(),
            ),
            20,
        );
        let member_info = info(vec![named(&carol_sk, "Carol")]);

        let (author, preview) = expect_quote(resolve(
            &forged,
            &state(vec![real, forged.clone()]),
            &member_info,
        ));
        assert_eq!(author, "Carol");
        assert_eq!(preview, "what Carol actually said");

        // A snapshot pointing at a message that never existed renders nothing.
        let fabricated = authored(
            owner,
            &forger_sk,
            RoomMessageBody::reply(
                "look what Alice wrote".to_string(),
                MessageId(freenet_scaffold::util::fast_hash(b"no such message")),
                "Alice".to_string(),
                "something Alice never said".to_string(),
            ),
            30,
        );
        let ctx = resolve(&fabricated, &state(vec![fabricated.clone()]), &member_info);
        assert_eq!(ctx, ReplyStrip::Unavailable);
    }

    /// Action and event messages live in `messages` but are never rendered as
    /// rows. Quoting one would put machine copy ("[Reaction 👍 to …]", "joined
    /// the room") on screen as if it were the author's words, and point
    /// scroll-to-original at a `msg-{id}` element that does not exist.
    #[test]
    fn quote_of_an_action_or_event_message_is_hidden() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);
        let member_info = info(vec![named(&alice_sk, "Alice")]);

        let anchor = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("anchor".to_string()),
            5,
        );
        let action = authored(
            owner,
            &alice_sk,
            RoomMessageBody::reaction(anchor.id(), "\u{1f44d}".to_string()),
            10,
        );
        let event = authored(owner, &alice_sk, RoomMessageBody::join_event(), 11);

        for target in [&action, &event] {
            let reply = authored(
                owner,
                &bob_sk,
                RoomMessageBody::reply(
                    "quoting a non-message".to_string(),
                    target.id(),
                    "Alice".to_string(),
                    "something plausible".to_string(),
                ),
                20,
            );
            let mut messages = state(vec![
                anchor.clone(),
                action.clone(),
                event.clone(),
                reply.clone(),
            ]);
            // Give the target an EDIT. Without this the filter is untestable:
            // resolution would already fail inside `target_plaintext` (an
            // action/event body has no text), so deleting the filter would keep
            // the test green. `effective_text` consults `edited_content` BEFORE
            // any content-type decode, and an event IS editable by its author —
            // so this is the real attack: post a join event, edit it to
            // arbitrary text, quote it. The filter is what stops that.
            messages
                .actions_state
                .edited_content
                .insert(target.id(), "attacker-chosen text".to_string());
            assert_eq!(
                resolve(&reply, &messages, &member_info),
                ReplyStrip::Unavailable,
                "a reply targeting {:?} must not render a quote",
                target.message.content.content_type()
            );
        }
    }

    /// A private target we cannot decrypt has NOT been re-read, so it must fall
    /// through to the placeholder. Quoting `decrypt_message_content`'s output
    /// would put a diagnostic string ("[Encrypted message - secret v1
    /// unavailable]") on screen as if it were the quoted author's words, while
    /// reporting the quote as verified.
    #[test]
    fn private_target_is_quoted_only_when_its_secret_is_available() {
        use crate::util::ecies::encrypt_with_symmetric_key;

        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);
        let member_info = info(vec![named(&alice_sk, "Alice")]);

        let secret_v1 = [7u8; 32];
        let (ciphertext, nonce) = encrypt_with_symmetric_key(
            &secret_v1,
            &TextContentV1::new("private words".to_string()).encode(),
        );
        let target = authored(
            owner,
            &alice_sk,
            RoomMessageBody::private(
                CONTENT_TYPE_TEXT,
                TEXT_CONTENT_VERSION,
                ciphertext,
                nonce,
                1,
            ),
            10,
        );
        // The reply itself is public so the test isolates the TARGET's
        // decryptability, which is the thing under test.
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "responding".to_string(),
                target.id(),
                "Alice".to_string(),
                "private words".to_string(),
            ),
            20,
        );
        let messages = state(vec![target, reply.clone()]);

        // Holding v1: the target is genuinely re-read.
        let with_secret = resolve_reply_strip(
            &reply.message.content,
            &messages,
            &member_info,
            &HashMap::from([(1u32, secret_v1)]),
            &HashMap::new(),
        );
        assert_eq!(expect_quote(with_secret).1, "private words");

        // Rotated past v1 (holding only v2): genuinely unavailable. Must NOT
        // quote the "[Encrypted message - secret vN unavailable]" diagnostic.
        assert_eq!(
            resolve_reply_strip(
                &reply.message.content,
                &messages,
                &member_info,
                &HashMap::from([(2u32, [9u8; 32])]),
                &HashMap::new(),
            ),
            ReplyStrip::Unavailable,
            "a target encrypted under a rotated-past version is unavailable"
        );

        // Cold start: `RoomData.secrets` is `#[serde(skip)]`, so an established
        // private room transiently holds NOTHING on every page load. That is
        // "still decrypting", not "unavailable" — flashing the placeholder over
        // every reply on every load is the freenet/river#284 alarm class. No
        // strip at all, matching what the pre-fix code rendered here.
        assert_eq!(
            resolve_reply_strip(
                &reply.message.content,
                &messages,
                &member_info,
                &HashMap::new(),
                &HashMap::new(),
            ),
            ReplyStrip::NotAReply,
            "a room whose secrets have not rehydrated yet must not flash the \
             unavailable placeholder over every reply"
        );
    }

    /// A target whose author has no `member_info` record yet (sync lag) still
    /// renders its text, attributed to the same "Unknown" the message header
    /// uses rather than to the replier's snapshot name.
    #[test]
    fn quote_of_target_with_unsynced_author_is_attributed_unknown() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let original = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("hello".to_string()),
            10,
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "hi".to_string(),
                original.id(),
                "Alice".to_string(),
                "hello".to_string(),
            ),
            20,
        );

        let (author, _) = expect_quote(resolve(
            &reply,
            &state(vec![original, reply.clone()]),
            &info(vec![]),
        ));
        assert_eq!(author, "Unknown");
    }

    /// The preview is truncated so a long quoted message cannot dominate the
    /// row. Truncation happens after mention/markdown cleaning.
    #[test]
    fn quote_preview_is_truncated() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let long = "x".repeat(500);
        let original = authored(owner, &alice_sk, RoomMessageBody::public(long.clone()), 10);
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "short".to_string(),
                original.id(),
                "Alice".to_string(),
                long,
            ),
            20,
        );

        let (_, preview) = expect_quote(resolve(
            &reply,
            &state(vec![original, reply.clone()]),
            &info(vec![named(&alice_sk, "Alice")]),
        ));
        assert_eq!(preview.chars().count(), 100);
    }

    /// A private reply whose own secret we lack cannot even be decoded, so we
    /// cannot tell what it quotes. It is still a REPLY (`content_type` is
    /// cleartext on the `Private` variant), so it reports `Unavailable` rather
    /// than silently dropping the strip — UNLESS we hold no secrets at all,
    /// which is the cold-start window and must look like nothing. riverctl
    /// reports the same for both.
    #[test]
    fn undecodable_private_reply_reports_unavailable() {
        use crate::util::ecies::encrypt_with_symmetric_key;
        use river_core::room_state::content::{ReplyContentV1, REPLY_CONTENT_VERSION};

        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);
        let member_info = info(vec![named(&alice_sk, "Alice")]);

        let secret = [3u8; 32];
        let target = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("target text".to_string()),
            10,
        );
        let (ciphertext, nonce) = encrypt_with_symmetric_key(
            &secret,
            &ReplyContentV1::new(
                "sealed reply".to_string(),
                target.id(),
                "SNAPSHOT AUTHOR".to_string(),
                "SNAPSHOT PREVIEW".to_string(),
            )
            .encode(),
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::private(
                river_core::room_state::content::CONTENT_TYPE_REPLY,
                REPLY_CONTENT_VERSION,
                ciphertext,
                nonce,
                4,
            ),
            20,
        );
        let messages = state(vec![target, reply.clone()]);

        // With the secret the quote resolves against the live target.
        let with_secret = resolve_reply_strip(
            &reply.message.content,
            &messages,
            &member_info,
            &HashMap::from([(4u32, secret)]),
            &HashMap::new(),
        );
        assert_eq!(expect_quote(with_secret).1, "target text");

        // Holding a DIFFERENT version — the room rotated past v4 — we cannot
        // read the reply at all, but we still know it IS one, so say so.
        assert_eq!(
            resolve_reply_strip(
                &reply.message.content,
                &messages,
                &member_info,
                &HashMap::from([(5u32, [1u8; 32])]),
                &HashMap::new(),
            ),
            ReplyStrip::Unavailable
        );

        // Holding NO secrets at all is the cold-start window, not a real
        // failure: render nothing rather than alarming the user.
        assert_eq!(
            resolve(&reply, &messages, &member_info),
            ReplyStrip::NotAReply,
            "cold start must not flash the placeholder"
        );
    }

    /// A PUBLIC reply can quote a PRIVATE target: the composer deliberately
    /// falls back to sending a reply publicly when the room secret is missing.
    /// So the target-side cold-start path is reachable even though the reply
    /// itself decoded fine, and it must behave like the reply-side one.
    #[test]
    fn public_reply_to_undecryptable_private_target() {
        use crate::util::ecies::encrypt_with_symmetric_key;
        use river_core::room_state::content::TEXT_CONTENT_VERSION;

        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);
        let member_info = info(vec![named(&alice_sk, "Alice")]);

        let secret = [8u8; 32];
        let (ciphertext, nonce) = encrypt_with_symmetric_key(
            &secret,
            &TextContentV1::new("sealed target".to_string()).encode(),
        );
        let target = authored(
            owner,
            &alice_sk,
            RoomMessageBody::private(
                CONTENT_TYPE_TEXT,
                TEXT_CONTENT_VERSION,
                ciphertext,
                nonce,
                3,
            ),
            10,
        );
        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::reply(
                "public reply".to_string(),
                target.id(),
                "SNAPSHOT AUTHOR".to_string(),
                "SNAPSHOT PREVIEW".to_string(),
            ),
            20,
        );
        let messages = state(vec![target, reply.clone()]);

        let resolve_with = |secrets: HashMap<u32, [u8; 32]>| {
            resolve_reply_strip(
                &reply.message.content,
                &messages,
                &member_info,
                &secrets,
                &HashMap::new(),
            )
        };

        assert_eq!(
            expect_quote(resolve_with(HashMap::from([(3u32, secret)]))).1,
            "sealed target"
        );
        assert_eq!(
            resolve_with(HashMap::from([(4u32, [1u8; 32])])),
            ReplyStrip::Unavailable,
            "rotated past the target's version is genuinely unavailable"
        );
        assert_eq!(
            resolve_with(HashMap::new()),
            ReplyStrip::NotAReply,
            "holding no secrets at all is the cold-start window, not a failure"
        );
    }

    /// A reply body carrying undecodable payload bytes. Any member can post one
    /// — the contract treats message content as opaque — and it IS a reply, so
    /// it must be reported unavailable rather than silently dropped. This also
    /// pins that `pending_decryption`'s `Private` guard is load-bearing:
    /// simplifying it to a bare `secrets.is_empty()` would swallow this case.
    #[test]
    fn undecodable_public_reply_reports_unavailable() {
        use river_core::room_state::content::{CONTENT_TYPE_REPLY, REPLY_CONTENT_VERSION};

        let owner_sk = signing_key(1);
        let bob_sk = signing_key(3);
        let owner = member_id_of(&owner_sk);

        let reply = authored(
            owner,
            &bob_sk,
            RoomMessageBody::public_raw(
                CONTENT_TYPE_REPLY,
                REPLY_CONTENT_VERSION,
                vec![0xff, 0x00, 0xff],
            ),
            20,
        );

        assert_eq!(
            resolve(&reply, &state(vec![reply.clone()]), &info(vec![])),
            ReplyStrip::Unavailable
        );
    }

    /// A plain message is not a reply, so it gets no strip of either kind.
    #[test]
    fn plain_message_has_no_reply_strip() {
        let owner_sk = signing_key(1);
        let alice_sk = signing_key(2);
        let owner = member_id_of(&owner_sk);

        let plain = authored(
            owner,
            &alice_sk,
            RoomMessageBody::public("just a message".to_string()),
            10,
        );

        let ctx = resolve(&plain, &state(vec![plain.clone()]), &info(vec![]));
        assert_eq!(ctx, ReplyStrip::NotAReply);
    }
}

/// Tests for [`group_messages`]' clock handling.
///
/// These are possible at all because the receive-time snapshot is now a
/// parameter: the function used to read the `RECEIVE_TIMES` `GlobalSignal`
/// per message, which panics outside a Dioxus runtime.
#[cfg(test)]
mod group_messages_clock_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use std::time::{Duration as StdDuration, UNIX_EPOCH};

    fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn member_id_of(sk: &SigningKey) -> MemberId {
        MemberId::from(&sk.verifying_key())
    }

    /// A public text message from `sk`, stamped with the sender's clock.
    fn message_at(owner: MemberId, sk: &SigningKey, sent: DateTime<Utc>) -> AuthorizedMessageV1 {
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: owner,
                author: member_id_of(sk),
                time: (UNIX_EPOCH
                    + StdDuration::from_millis(sent.timestamp_millis().max(0) as u64))
                .into(),
                content: RoomMessageBody::public("hello".to_string()),
            },
            sk,
        )
    }

    fn state(messages: Vec<AuthorizedMessageV1>) -> MessagesV1 {
        MessagesV1 {
            messages,
            actions_state: Default::default(),
        }
    }

    fn info(sk: &SigningKey, nickname: &str) -> MemberInfoV1 {
        MemberInfoV1 {
            member_info: vec![AuthorizedMemberInfo::new(
                MemberInfo::new_public(member_id_of(sk), 1, nickname.to_string()),
                sk,
            )],
        }
    }

    fn group(
        messages: &MessagesV1,
        member_info: &MemberInfoV1,
        me: MemberId,
        receive_times: &ReceiveTimes,
        fallback_now: DateTime<Utc>,
    ) -> Vec<DisplayItem> {
        group_messages(
            messages,
            member_info,
            Some(me),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            // No protected names, so no ⚠ warning can fire — these tests are
            // about the clock, and an empty checker keeps them about only that.
            &ImpersonationChecker::default(),
            me,
            &crate::util::name_collision::NameTags::default(),
            MessageClock {
                receive_times,
                fallback_now,
            },
        )
    }

    /// freenet/river#1213: two authors whose names fold together both get a
    /// member-ID tag on their author line, a mention chip naming one of them
    /// carries it, and the event summary does too. A third author with a
    /// unique name gets none.
    #[test]
    fn colliding_author_names_carry_member_id_tags() {
        use crate::util::name_collision::NameTags;
        let owner = signing_key(70);
        let owner_id = member_id_of(&owner);
        let (a, b, c) = (signing_key(71), signing_key(72), signing_key(73));
        let now = Utc::now();
        let mut mention = message_at(owner_id, &b, now + chrono::Duration::minutes(10));
        mention = AuthorizedMessageV1::new(
            MessageV1 {
                content: RoomMessageBody::public(format!(
                    "hi {}",
                    river_core::mention::encode_mention(member_id_of(&a), "Alice")
                )),
                ..mention.message
            },
            &b,
        );
        let messages = state(vec![
            message_at(owner_id, &a, now),
            mention,
            message_at(owner_id, &c, now + chrono::Duration::minutes(20)),
        ]);
        let mut member_info = info(&a, "Alice");
        member_info
            .member_info
            .extend(info(&b, "ALICE").member_info);
        member_info
            .member_info
            .extend(info(&c, "Carol").member_info);
        let names: HashMap<MemberId, String> = [
            (member_id_of(&a), "Alice".to_string()),
            (member_id_of(&b), "ALICE".to_string()),
            (member_id_of(&c), "Carol".to_string()),
        ]
        .into();
        let tags = NameTags::new(
            names.iter().map(|(id, n)| (*id, Some(n.as_str()))),
            |id: MemberId| crate::util::name_collision::member_id_text(id.0 .0),
        );
        let receive_times = ReceiveTimes::default();
        let items = group_messages(
            &messages,
            &member_info,
            Some(member_id_of(&c)),
            &HashMap::new(),
            &names,
            &HashMap::new(),
            &ImpersonationChecker::default(),
            owner_id,
            &tags,
            MessageClock {
                receive_times: &receive_times,
                fallback_now: now,
            },
        );
        let groups: Vec<&MessageGroup> = items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Messages(g) => Some(g),
                _ => None,
            })
            .collect();
        let tag_of = |sk: &SigningKey| {
            groups
                .iter()
                .find(|g| g.author_id == member_id_of(sk))
                .expect("a group per author")
                .author_tag
                .clone()
        };
        let (ta, tb) = (tag_of(&a), tag_of(&b));
        assert!(
            ta.is_some() && tb.is_some(),
            "both colliding authors are tagged"
        );
        assert_ne!(ta, tb);
        assert_eq!(tag_of(&c), None, "a unique name is not tagged");
        let chip_html = &groups
            .iter()
            .find(|g| g.author_id == member_id_of(&b))
            .unwrap()
            .messages[0]
            .content_html;
        assert!(
            chip_html.contains(&format!("Alice · {}", ta.unwrap())),
            "the mention chip names Alice with her tag: {chip_html}"
        );
    }

    /// freenet/river#1213: one person with two identities (two devices, or two
    /// joins) under one name is a legitimate case, as the reporter's was. Both
    /// author lines get a neutral member-ID tag and neither is marked as an
    /// impostor: the ⚠ stays for a name that resembles the owner's or a
    /// deputy's, which this one does not. The checker here protects the owner
    /// for real, so a ⚠ could fire if the tag path raised one.
    #[test]
    fn one_person_with_two_identities_gets_neutral_tags_and_no_warning() {
        use crate::util::confusable::{ProtectedName, ProtectedRole};
        use crate::util::name_collision::NameTags;
        let owner = signing_key(80);
        let owner_id = member_id_of(&owner);
        let (laptop, phone) = (signing_key(81), signing_key(82));
        let now = Utc::now();
        let messages = state(vec![
            message_at(owner_id, &laptop, now),
            message_at(owner_id, &phone, now + chrono::Duration::minutes(10)),
        ]);
        let mut member_info = info(&laptop, "Moralchad");
        member_info
            .member_info
            .extend(info(&phone, "Moralchad").member_info);
        let names: HashMap<MemberId, String> = [
            (member_id_of(&laptop), "Moralchad".to_string()),
            (member_id_of(&phone), "Moralchad".to_string()),
            (owner_id, "Room Owner".to_string()),
        ]
        .into();
        let tags = NameTags::new(
            names.iter().map(|(id, n)| (*id, Some(n.as_str()))),
            |id: MemberId| crate::util::name_collision::member_id_text(id.0 .0),
        );
        let checker = ImpersonationChecker::new(vec![ProtectedName::new(
            ProtectedRole::Owner,
            "Room Owner",
            owner_id,
        )]);
        let receive_times = ReceiveTimes::default();
        let items = group_messages(
            &messages,
            &member_info,
            Some(owner_id),
            &HashMap::new(),
            &names,
            &HashMap::new(),
            &checker,
            owner_id,
            &tags,
            MessageClock {
                receive_times: &receive_times,
                fallback_now: now,
            },
        );
        let groups: Vec<&MessageGroup> = items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Messages(g) => Some(g),
                _ => None,
            })
            .collect();
        assert_eq!(groups.len(), 2, "one group per identity");
        for g in &groups {
            assert!(g.author_tag.is_some(), "both identities are tagged");
            assert!(
                g.author_impersonation.is_none(),
                "neither identity is marked as an impostor"
            );
        }
        assert_ne!(groups[0].author_tag, groups[1].author_tag);
    }

    /// A room whose local identity is unknown must still render its history.
    ///
    /// The regression this pins is user-visible and severe: `message_groups`
    /// used to bail to `None` here, and the `None` arm renders
    /// "No messages yet. Start the conversation!" — so a room full of history
    /// would look empty. `signing_key()`'s own contract is to leave the rest of
    /// the room readable (freenet/river#555 is the precedent for this exact
    /// wrong render).
    ///
    /// The identity is needed here only for cosmetics, so it degrades to
    /// "not me" rather than to nothing.
    #[test]
    fn messages_still_render_when_the_local_identity_is_unknown() {
        let owner = signing_key(60);
        let owner_id = member_id_of(&owner);
        let a = signing_key(61);
        let b = signing_key(62);
        let now = Utc::now();
        let messages = state(vec![
            message_at(owner_id, &a, now),
            message_at(owner_id, &b, now + chrono::Duration::minutes(1)),
        ]);
        let mut member_info = info(&a, "Alice");
        member_info.member_info.extend(info(&b, "Bob").member_info);
        let receive_times = ReceiveTimes::default();

        let known = group_messages(
            &messages,
            &member_info,
            Some(member_id_of(&a)),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &ImpersonationChecker::default(),
            owner_id,
            &crate::util::name_collision::NameTags::default(),
            MessageClock {
                receive_times: &receive_times,
                fallback_now: now,
            },
        );
        let unknown = group_messages(
            &messages,
            &member_info,
            None,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &ImpersonationChecker::default(),
            owner_id,
            &crate::util::name_collision::NameTags::default(),
            MessageClock {
                receive_times: &receive_times,
                fallback_now: now,
            },
        );

        // Precondition, so this cannot pass on an empty fixture.
        assert!(
            !known.is_empty(),
            "fixture must produce groups with a known identity"
        );
        assert_eq!(
            unknown.len(),
            known.len(),
            "every message must still render with no local identity — an empty \
             result is what makes the UI claim the room has no messages"
        );

        // The only difference is the cosmetic: nothing is attributed to "me".
        let self_flags: Vec<bool> = unknown
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Messages(g) => Some(g.is_self),
                _ => None,
            })
            .collect();
        assert!(
            !self_flags.is_empty() && self_flags.iter().all(|f| !f),
            "with an unknown identity nothing is 'mine' — but nothing is \
             mis-attributed either"
        );
    }

    fn only_group(items: &[DisplayItem]) -> &MessageGroup {
        match items {
            [DisplayItem::Messages(g)] => g,
            other => panic!(
                "expected exactly one message group, got {} items",
                other.len()
            ),
        }
    }

    fn at(ms: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp_millis(ms).expect("valid timestamp")
    }

    /// Backlog 1286: a group is split by its claimed times, not the times drawn.
    /// The second message is drawn at its arrival, beside the first, and is
    /// still dated ahead.
    #[test]
    fn the_seen_end_splits_a_group_at_its_claimed_times() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);
        let now = at(1_700_000_000_000);
        let honest = message_at(owner_id, &alice, now);
        let ahead = message_at(owner_id, &alice, now + chrono::Duration::hours(6));
        let mut receive_times = ReceiveTimes::new();
        for m in [&honest, &ahead] {
            receive_times.insert(m.id().0 .0, now.timestamp_millis() as f64);
        }
        let items = group(
            &state(vec![honest.clone(), ahead.clone()]),
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            now,
        );
        assert_eq!(only_group(&items).messages.len(), 2);
        let end = history_scroll::seen_end(&items, owner.verifying_key(), now.timestamp_millis())
            .unwrap();
        assert_eq!(end.settled, Some(honest.id()));
        assert_eq!(end.ahead, vec![ahead.id()]);
    }

    /// A message from a clock that runs an hour fast is pinned to when THIS
    /// client first saw it — not to "now", which moves on every render.
    ///
    /// This is the assertion that fails if the clamp target goes back to
    /// `Utc::now()`: `now` and `first_seen` are deliberately far apart.
    #[test]
    fn future_timestamp_is_clamped_to_first_seen_not_to_now() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let now = at(1_700_000_000_000);
        let first_seen = now - chrono::Duration::minutes(10);
        let sent = now + chrono::Duration::hours(1);

        let msg = message_at(owner_id, &alice, sent);
        let mut receive_times = ReceiveTimes::new();
        receive_times.insert(msg.id().0 .0, first_seen.timestamp_millis() as f64);

        let items = group(
            &state(vec![msg]),
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            now,
        );
        let g = only_group(&items);

        assert!(
            g.messages[0].time_clamped,
            "a future timestamp must be flagged clamped"
        );
        assert_eq!(
            g.messages[0].time, first_seen,
            "the clamp target must be when we first saw the message, not the \
             render's wall clock"
        );
    }

    /// Same input, two renders a minute apart: identical grouping, and both
    /// pinned to the arrival time. The old code read `Utc::now()` inside the
    /// loop, so a clock-skewed message re-timed itself on every render.
    ///
    /// The send time is deliberately far in the future in ABSOLUTE terms, not
    /// merely relative to the fixture's `now`: a fixture-relative future is
    /// already in the past by the time the suite runs, so the clamp branch
    /// would never be taken and the test could not fail. The explicit
    /// `first_seen` assertions are what make it fail rather than a
    /// `first == later` comparison, which would otherwise pass on two
    /// `Utc::now()` reads that happen to land in the same instant.
    #[test]
    fn grouping_is_idempotent_across_renders() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let now = at(1_700_000_000_000);
        let first_seen = now - chrono::Duration::minutes(10);
        // Year 4000-ish: later than any clock this test could run against.
        let msg = message_at(owner_id, &alice, at(64_060_588_800_000));
        let mut receive_times = ReceiveTimes::new();
        receive_times.insert(msg.id().0 .0, first_seen.timestamp_millis() as f64);

        let messages = state(vec![msg]);
        let member_info = info(&alice, "Alice");

        let first = group(&messages, &member_info, owner_id, &receive_times, now);
        let later = group(
            &messages,
            &member_info,
            owner_id,
            &receive_times,
            now + chrono::Duration::minutes(1),
        );

        assert_eq!(only_group(&first).messages[0].time, first_seen);
        assert_eq!(only_group(&later).messages[0].time, first_seen);
        assert!(
            first == later,
            "a clock-skewed message must group identically on a later render"
        );
    }

    /// No recorded arrival (an older message restored from contract state, or
    /// one whose entry aged out of the 24h window): fall back to the pass-wide
    /// "now", which is the pre-existing behaviour.
    #[test]
    fn unknown_first_seen_falls_back_to_the_pass_wide_now() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let now = at(1_700_000_000_000);
        let msg = message_at(owner_id, &alice, now + chrono::Duration::hours(1));

        let items = group(
            &state(vec![msg]),
            &info(&alice, "Alice"),
            owner_id,
            &ReceiveTimes::new(),
            now,
        );
        let g = only_group(&items);

        assert!(g.messages[0].time_clamped);
        assert_eq!(g.messages[0].time, now);
    }

    /// The case the clamp-target change actually creates: a timestamp in the
    /// PAST relative to the render, but later than when we received the
    /// message. The old code compared against `Utc::now()`, so it left this
    /// alone; the new code clamps it, because a send time after the arrival
    /// time is not something an accurate clock produces.
    ///
    /// This is the assertion that would have caught the change slipping in
    /// unnoticed — `past_timestamps_are_never_rewritten` below passes either
    /// way, so on its own it pins nothing about this fix.
    #[test]
    fn a_timestamp_later_than_arrival_is_clamped_even_though_it_is_in_the_past() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let now = at(1_700_000_000_000);
        let first_seen = now - chrono::Duration::hours(2);
        let sent = now - chrono::Duration::hours(1);

        let msg = message_at(owner_id, &alice, sent);
        let mut receive_times = ReceiveTimes::new();
        receive_times.insert(msg.id().0 .0, first_seen.timestamp_millis() as f64);

        let items = group(
            &state(vec![msg]),
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            now,
        );
        let g = only_group(&items);

        assert!(
            g.messages[0].time_clamped,
            "a send time an hour after arrival is skew, even though it is in \
             the past relative to this render"
        );
        assert_eq!(g.messages[0].time, first_seen);
    }

    /// Skew inside the tolerance is left alone and NOT flagged.
    ///
    /// Without the tolerance the clamp target's move from "now at render" to
    /// "arrival" would silently widen the flag: the old comparison carried the
    /// whole propagation delay as slack, the new one carries none, so every
    /// message from any peer whose clock is a few seconds fast would render
    /// with the "clock may be wrong" marker.
    #[test]
    fn skew_within_the_tolerance_is_left_alone() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let now = at(1_700_000_000_000);
        let first_seen = now - chrono::Duration::minutes(10);
        // Ahead of arrival, but by less than CLOCK_SKEW_TOLERANCE_SECS.
        let sent = first_seen + chrono::Duration::seconds(CLOCK_SKEW_TOLERANCE_SECS - 1);

        let msg = message_at(owner_id, &alice, sent);
        let mut receive_times = ReceiveTimes::new();
        receive_times.insert(msg.id().0 .0, first_seen.timestamp_millis() as f64);

        let items = group(
            &state(vec![msg]),
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            now,
        );
        let g = only_group(&items);

        assert!(
            !g.messages[0].time_clamped,
            "a few seconds of clock skew is normal and must not put a \
             \"sender's clock may be wrong\" marker on the message"
        );
        assert_eq!(
            g.messages[0].time, sent,
            "and the time must be left as sent"
        );
    }

    /// A timestamp that is merely in the past is left exactly as the sender
    /// wrote it, whether or not we have an arrival time for it.
    ///
    /// Passes against the pre-fix code too — it is here to pin the unchanged
    /// half, not the change. See
    /// `a_timestamp_later_than_arrival_is_clamped_even_though_it_is_in_the_past`
    /// for the assertion that depends on the fix.
    #[test]
    fn past_timestamps_are_never_rewritten() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let now = at(1_700_000_000_000);
        let sent = now - chrono::Duration::hours(2);
        let msg = message_at(owner_id, &alice, sent);
        let mut receive_times = ReceiveTimes::new();
        receive_times.insert(
            msg.id().0 .0,
            (now - chrono::Duration::hours(1)).timestamp_millis() as f64,
        );

        let items = group(
            &state(vec![msg]),
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            now,
        );
        let g = only_group(&items);

        assert!(!g.messages[0].time_clamped);
        assert_eq!(g.messages[0].time, sent);
    }

    /// A tail stamped far ahead with no arrival time is clamped to the pass's
    /// "now", which moves on every pass; its arrival identity must not.
    #[test]
    fn the_newest_key_ignores_the_fallback_clock() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let now = at(1_700_000_000_000);
        let messages = state(vec![message_at(
            owner_id,
            &alice,
            now + chrono::Duration::minutes(10),
        )]);
        let member_info = info(&alice, "Alice");
        let receive_times = ReceiveTimes::new();

        let first = group(&messages, &member_info, owner_id, &receive_times, now);
        let later = group(
            &messages,
            &member_info,
            owner_id,
            &receive_times,
            now + chrono::Duration::seconds(30),
        );
        assert_ne!(
            only_group(&first).messages[0].time,
            only_group(&later).messages[0].time,
            "premise: the display time follows the fallback clock"
        );

        assert_eq!(newest_key(&first), newest_key(&later));
    }

    /// A new tail clamped to an arrival earlier than the previous tail's
    /// unclamped time is still later in display order: an arrival.
    #[test]
    fn a_new_tail_clamped_below_the_previous_one_is_an_arrival() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);

        let received = at(1_700_000_000_000);
        let a = message_at(owner_id, &alice, received + chrono::Duration::seconds(50));
        let b = message_at(owner_id, &alice, received + chrono::Duration::seconds(130));
        let mut receive_times = ReceiveTimes::new();
        receive_times.insert(a.id().0 .0, received.timestamp_millis() as f64);
        receive_times.insert(
            b.id().0 .0,
            (received + chrono::Duration::seconds(10)).timestamp_millis() as f64,
        );
        let member_info = info(&alice, "Alice");
        let now = received + chrono::Duration::seconds(20);

        let before = group(
            &state(vec![a.clone()]),
            &member_info,
            owner_id,
            &receive_times,
            now,
        );
        let after = group(
            &state(vec![a, b]),
            &member_info,
            owner_id,
            &receive_times,
            now,
        );
        let tail = |items: &[DisplayItem]| match items.last() {
            Some(DisplayItem::Messages(g)) => g.messages.last().expect("a message").time,
            _ => panic!("expected a message group last"),
        };
        assert!(
            tail(&after) < tail(&before),
            "premise: the new tail displays earlier than the previous one"
        );

        assert!(is_arrival(
            newest_key(&before).as_ref(),
            newest_key(&after).as_ref(),
            false
        ));
    }

    /// One same-author run: each message from `alice`, with the sender's
    /// time and when this client first saw it, both relative to `base`.
    fn timed_run(
        owner_id: MemberId,
        alice: &SigningKey,
        base: DateTime<Utc>,
        times: &[(i64, i64)],
    ) -> (MessagesV1, ReceiveTimes, Vec<MessageId>) {
        let mut receive_times = ReceiveTimes::new();
        let mut ids = Vec::new();
        let messages = times
            .iter()
            .map(|&(sent, received)| {
                let msg = message_at(owner_id, alice, base + chrono::Duration::seconds(sent));
                receive_times.insert(
                    msg.id().0 .0,
                    (base + chrono::Duration::seconds(received)).timestamp_millis() as f64,
                );
                ids.push(msg.id());
                msg
            })
            .collect();
        (state(messages), receive_times, ids)
    }

    fn rfc3339(time: DateTime<Utc>) -> String {
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    const CLAMP_NOTE: &str = "sender's clock may be ahead of yours";

    fn header_of(group: &MessageGroup) -> TimeLabels {
        header_time_labels(group).expect("a rendered group has a first message")
    }

    /// The header beside the name describes the group's FIRST message, not
    /// the group: a later message from a fast clock must not mark the first
    /// one's time as clamped. The continuation row says so itself.
    #[test]
    fn a_clamped_later_message_does_not_mark_the_header_clamped() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);
        let base = at(1_700_000_000_000);
        // Accurate, 2s in transit; then an hour ahead, pulled back to arrival.
        let (messages, receive_times, _) =
            timed_run(owner_id, &alice, base, &[(-120, -118), (3600, -60)]);

        let items = group(
            &messages,
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            base,
        );
        let g = only_group(&items);
        assert_eq!(g.messages.len(), 2, "premise: one group of two");
        assert!(g.messages[1].time_clamped, "premise: the second is clamped");

        let header = header_of(g);
        assert!(!header.clamped, "the accurate first message is not clamped");
        assert!(!header.shown.starts_with('~'), "no clamp mark: {header:?}");
        assert!(!header.title.contains(CLAMP_NOTE), "{header:?}");
        assert!(
            header.title.ends_with(" (received after 2s delay)"),
            "{header:?}"
        );
        assert_eq!(
            header.datetime,
            rfc3339(base - chrono::Duration::seconds(120))
        );

        let second = row_time_labels(&g.messages[1]);
        assert!(second.clamped, "the continuation carries its own clamp");
        assert!(second.shown.starts_with('~'), "{second:?}");
        assert!(second.title.contains(CLAMP_NOTE), "{second:?}");
        assert_eq!(
            second.datetime,
            rfc3339(base - chrono::Duration::seconds(60))
        );
    }

    /// The other order: a clamped first message marks the header, and an
    /// accurate continuation is neither marked nor explained as clamped.
    #[test]
    fn an_accurate_continuation_after_a_clamped_first_message_is_its_own() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);
        let base = at(1_700_000_000_000);
        let (messages, receive_times, _) =
            timed_run(owner_id, &alice, base, &[(3600, -120), (-60, -53)]);

        let items = group(
            &messages,
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            base,
        );
        let g = only_group(&items);
        assert_eq!(g.messages.len(), 2, "premise: one group of two");

        let header = header_of(g);
        assert!(
            header.clamped && header.shown.starts_with('~'),
            "{header:?}"
        );
        assert!(header.title.contains(CLAMP_NOTE), "{header:?}");
        assert_eq!(
            header.datetime,
            rfc3339(base - chrono::Duration::seconds(120))
        );

        let second = row_time_labels(&g.messages[1]);
        assert!(
            !second.clamped && !second.shown.starts_with('~'),
            "{second:?}"
        );
        assert!(!second.title.contains(CLAMP_NOTE), "{second:?}");
        assert!(
            second.title.ends_with(" (received after 7s delay)"),
            "{second:?}"
        );
        assert_eq!(
            second.datetime,
            rfc3339(base - chrono::Duration::seconds(60))
        );
    }

    /// Each row explains its own propagation delay; the header's is the first
    /// message's only.
    #[test]
    fn each_message_shows_its_own_receive_delay() {
        let owner = signing_key(1);
        let alice = signing_key(2);
        let owner_id = member_id_of(&owner);
        let base = at(1_700_000_000_000);
        let (messages, receive_times, _) =
            timed_run(owner_id, &alice, base, &[(-120, -118), (-60, -49)]);

        let items = group(
            &messages,
            &info(&alice, "Alice"),
            owner_id,
            &receive_times,
            base,
        );
        let g = only_group(&items);
        assert_eq!(g.messages.len(), 2, "premise: one group of two");

        let header = header_of(g);
        assert!(
            header.title.ends_with(" (received after 2s delay)"),
            "{header:?}"
        );
        let second = row_time_labels(&g.messages[1]);
        assert!(
            second.title.ends_with(" (received after 11s delay)"),
            "{second:?}"
        );
        assert_eq!(
            row_time_labels(&g.messages[0]),
            header,
            "the header and the first row's labels are one formatter's"
        );
    }

    /// An own delete still being signed removes the group's first message
    /// after grouping (`pending_effects.rs`). The header then describes the
    /// message now first, not the removed one; when the delete fails and its
    /// effect goes, the next pass shows the original first message again.
    #[test]
    fn a_pending_delete_of_the_first_message_moves_the_header_to_the_next() {
        let owner = signing_key(1);
        let me = signing_key(2);
        let owner_id = member_id_of(&owner);
        let my_id = member_id_of(&me);
        let base = at(1_700_000_000_000);
        // A clamped first message, then an accurate one 7s in transit, so the
        // header's clamp and delay both change with the first message.
        let (messages, receive_times, ids) =
            timed_run(owner_id, &me, base, &[(3600, -120), (-60, -53)]);
        let member_info = info(&me, "Me");
        let pass = |effects: &[outbox::PendingEffect]| {
            let mut items = group_messages(
                &messages,
                &member_info,
                Some(my_id),
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                &ImpersonationChecker::default(),
                owner_id,
                &crate::util::name_collision::NameTags::default(),
                MessageClock {
                    receive_times: &receive_times,
                    fallback_now: base,
                },
            );
            apply_pending_effects(&mut items, effects, my_id, &HashMap::new());
            items
        };
        let committed = pass(&[]);
        let first = only_group(&committed);
        assert_eq!(first.messages.len(), 2, "premise: one group of two");
        let original = header_of(first);
        assert!(original.clamped, "premise: {original:?}");

        let deleting = pass(&[outbox::PendingEffect::Delete {
            target: ids[0].clone(),
        }]);
        let g = only_group(&deleting);
        assert_eq!(g.messages.len(), 1, "premise: the first message is hidden");
        let header = header_of(g);
        assert!(
            !header.clamped && !header.shown.starts_with('~'),
            "{header:?}"
        );
        assert!(
            header.title.ends_with(" (received after 7s delay)"),
            "{header:?}"
        );
        assert_eq!(
            header.datetime,
            rfc3339(base - chrono::Duration::seconds(60))
        );

        let rolled_back = pass(&[]);
        assert_eq!(
            header_of(only_group(&rolled_back)),
            original,
            "the failed delete's rollback restores the first message's time"
        );
    }

    #[test]
    fn time_labels_mark_only_a_clamped_time_and_explain_a_delay() {
        let t = at(1_700_000_000_000);
        let plain = time_labels(t, false, None);
        assert_eq!(plain.shown, format_utc_as_local_time(t.timestamp_millis()));
        assert_eq!(
            plain.title,
            format_utc_as_full_datetime(t.timestamp_millis())
        );
        assert_eq!(plain.datetime, "2023-11-14T22:13:20.000Z");
        let delayed = time_labels(t, false, Some(90));
        assert_eq!(delayed.shown, plain.shown);
        assert_eq!(
            delayed.title,
            format!("{} (received after 1m delay)", plain.title)
        );
        let clamped = time_labels(t, true, None);
        assert_eq!(clamped.shown, format!("~{}", plain.shown));
        assert!(clamped.title.starts_with(&plain.title) && clamped.title.contains(CLAMP_NOTE));
    }
}
