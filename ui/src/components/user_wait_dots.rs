//! The ten wave dots that say a user action is still on its way, and where
//! they show.
//!
//! Two reasons light them, only while the socket is connected (connecting
//! and reconnecting are the connection pill's to explain; a mark made before
//! a reconnect shows again once connected):
//!
//! - **Joining a room** (an invitation whose join is pending or subscribing,
//!   `PENDING_INVITES`), anywhere. Its outcome is the join flow's; these dots
//!   never decide it. The one screen-reader announcement is for this reason
//!   ([`UserWaitStatus`]).
//! - **A room change on its way** (an edit or a delete, marked in
//!   `app/user_waits.rs`), in that room only. Best effort: see that module.
//!   Sending a message or a reply lights nothing; the composer keeps its
//!   draft instead (`conversation/message_input.rs`). A reaction lights
//!   nothing either.
//!
//! # One visible host
//!
//! The reason is shared; a mounted host paints it only while nothing covers
//! it (`covered`): an app modal (the rooms rail's Enter invite code and
//! Import ID dialogs among them), the Discover view, the room's delete
//! confirmation or newcomer-ban dialog, the DM thread, the mobile message
//! sheet, or, below 48rem, the Rooms or Members panel that replaces the chat. At 48rem and wider the Members panel sits
//! beside the chat and covers nothing. The room dock and the Welcome slot are
//! never on screen together; a covering surface paints nothing here, so
//! covering a room hides its dots at once rather than leaving them under a
//! translucent backdrop.
//!
//! Each host stays mounted and says two things: whether there is activity
//! (`data-active`, logical, which also drives the room spacer) and whether it
//! is the owner (`data-owner`). `main.css` paints only an owner with
//! activity: dots appear 300 ms after activity starts (also on a host
//! mounting with activity already under way, through `@starting-style`), fade
//! over 200 ms when it ends, and vanish at once when the host stops being the
//! owner, whatever its fade. A pending operation does not depend on any of
//! this: a host unmounting, or losing ownership, ends no work and certifies
//! nothing.
//!
//! The room spacer (`RoomWaitSpacer`, after `bottom-sentinel` in
//! `#chat-content`) makes room for the dock at the end of the history. It
//! opens with the dots and collapses once they have faded; only the room
//! dock's ownership opens it, and losing ownership starts its collapse.

use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
use crate::components::app::user_waits::USER_WAITS;
use crate::components::app::{
    MobileView, CREATE_ROOM_MODAL, CURRENT_ROOM, EDIT_ROOM_MODAL, MEMBER_INFO_MODAL, MOBILE_VIEW,
    NOTIFICATION_MODAL, PENDING_INVITES, SYNC_STATUS,
};
use crate::components::direct_messages::{INVITE_VIA_DM_PICKER, OPEN_DM_THREAD};
use crate::components::loading_dots::WaveDots;
use crate::components::members::Invitation;
use crate::util::signal_guard;
use dioxus::prelude::*;
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UserWaitReason {
    JoiningRoom,
    SendingRoomChange,
}

impl UserWaitReason {
    fn attr(self) -> &'static str {
        match self {
            Self::JoiningRoom => "joining-room",
            Self::SendingRoomChange => "sending",
        }
    }
}

/// Joining outranks the room's own change; nothing shows unless connected.
fn reason(connected: bool, joining: bool, room_change: bool) -> Option<UserWaitReason> {
    if !connected {
        return None;
    }
    if joining {
        Some(UserWaitReason::JoiningRoom)
    } else if room_change {
        Some(UserWaitReason::SendingRoomChange)
    } else {
        None
    }
}

/// The modals whose open state is a component's own signal rather than a
/// global, provided by `App` so the hosts can see them.
#[derive(Clone, Copy)]
pub(crate) struct LocalModals {
    pub receive_invitation: Signal<Option<Invitation>>,
    pub damaged_invitation: Signal<Option<String>>,
    pub invite_member: Signal<bool>,
    pub export_identity: Signal<bool>,
    /// The rooms rail's Enter invite code dialog (`RoomList`).
    pub join_with_code: Signal<bool>,
    /// The rooms rail's Import ID dialog (`RoomList`).
    pub import_identity: Signal<bool>,
}

/// Whether anything covers the conversation, and so the mounted host: an app
/// modal, the room's delete confirmation, the DM thread, the Discover view,
/// the mobile message sheet, or, below 48rem, the Rooms or Members panel
/// instead of the chat. Read fallibly: `None` when an input is contended (the
/// caller has anchored and schedules the nudge).
fn covering_now(delete_confirmation: bool, mobile_sheet: bool) -> Option<bool> {
    if delete_confirmation || mobile_sheet {
        return Some(true);
    }
    let local_modals = match try_consume_context::<LocalModals>() {
        Some(m) => {
            m.receive_invitation.try_read().ok()?.is_some()
                || m.damaged_invitation.try_read().ok()?.is_some()
                || *m.invite_member.try_read().ok()?
                || *m.export_identity.try_read().ok()?
                || *m.join_with_code.try_read().ok()?
                || *m.import_identity.try_read().ok()?
        }
        None => false,
    };
    let app_modal = local_modals
        || EDIT_ROOM_MODAL.try_read().ok()?.room.is_some()
        || NOTIFICATION_MODAL.try_read().ok()?.room.is_some()
        || MEMBER_INFO_MODAL.try_read().ok()?.member.is_some()
        || crate::components::conversation::newcomer_ban::PENDING_NEWCOMER_BAN
            .try_read()
            .ok()?
            .is_some()
        || CREATE_ROOM_MODAL.try_read().ok()?.show
        || INVITE_VIA_DM_PICKER.try_read().ok()?.is_some()
        || *crate::mentions_log::MENTIONS_OPEN.try_read().ok()?;
    if app_modal || delete_confirmation || mobile_sheet {
        return Some(true);
    }
    if OPEN_DM_THREAD.try_read().ok()?.is_some()
        || *crate::discover_view::DISCOVER_OPEN.try_read().ok()?
        || (crate::components::conversation::narrow_window_for_render()
            && *MOBILE_VIEW.try_read().ok()? != MobileView::Chat)
    {
        return Some(true);
    }
    Some(false)
}

/// The current reason, shared by every host. A contended input keeps the
/// last good reason for the current room on this mounted host (avoiding
/// carrying another room's `SendingRoomChange` across a room switch).
fn use_user_wait_reason() -> Option<UserWaitReason> {
    let snapshot = use_memo(move || {
        signal_guard::anchor();
        let Ok(connected) = SYNC_STATUS
            .try_read()
            .map(|s| matches!(*s, SynchronizerStatus::Connected))
        else {
            signal_guard::schedule_nudge();
            return None;
        };
        let Ok(joining) = PENDING_INVITES.try_read().map(|p| p.any_in_progress()) else {
            signal_guard::schedule_nudge();
            return None;
        };
        let Ok(room) = CURRENT_ROOM.try_read().map(|c| c.owner_key) else {
            signal_guard::schedule_nudge();
            return None;
        };
        let Ok(room_change) = USER_WAITS
            .try_read()
            .map(|w| room.is_some_and(|room| w.is_waiting(&room)))
        else {
            signal_guard::schedule_nudge();
            return None;
        };
        Some((room, reason(connected, joining, room_change)))
    });
    let last_good = use_hook(|| {
        Rc::new(Cell::new(
            None::<(Option<ed25519_dalek::VerifyingKey>, Option<UserWaitReason>)>,
        ))
    });
    signal_guard::anchor();
    let current_room = CURRENT_ROOM.try_peek().ok().map(|c| c.owner_key);
    match snapshot.try_read() {
        Ok(read) => {
            if let Some(entry) = *read {
                last_good.set(Some(entry));
            }
        }
        Err(_) => signal_guard::schedule_nudge(),
    }
    match (current_room, last_good.get()) {
        (Some(cur), Some((cached_room, cached_reason))) if cached_room == cur => cached_reason,
        (Some(_), Some((_, Some(UserWaitReason::JoiningRoom)))) => {
            Some(UserWaitReason::JoiningRoom)
        }
        (None, Some((_, cached_reason))) => cached_reason,
        _ => None,
    }
}

/// A mounted host's state: whether it owns the dots (nothing covers it) and
/// the current reason. A contended input keeps the last good covering; one
/// never read counts as covered, so nothing paints. `delete_confirmation`
/// and `mobile_sheet` are what only the conversation knows.
fn use_host_state(delete_confirmation: bool, mobile_sheet: bool) -> (bool, Option<UserWaitReason>) {
    let reason = use_user_wait_reason();
    let last_covered = use_hook(|| Rc::new(Cell::new(None)));
    signal_guard::anchor();
    let covered = match covering_now(delete_confirmation, mobile_sheet) {
        Some(covered) => {
            last_covered.set(Some(covered));
            covered
        }
        None => {
            signal_guard::schedule_nudge();
            delete_confirmation || mobile_sheet || last_covered.get().unwrap_or(true)
        }
    };
    (!covered, reason)
}

/// One host: decorative, always mounted where it is used.
#[component]
fn UserWaitDots(surface: &'static str, owner: bool, reason: Option<UserWaitReason>) -> Element {
    rsx! {
        div {
            class: "user-wait-dots",
            "data-testid": "user-wait-dots",
            "data-surface": surface,
            "data-owner": if owner { "true" } else { "false" },
            "data-active": if reason.is_some() { "true" } else { "false" },
            "data-reason": reason.map(UserWaitReason::attr).unwrap_or(""),
            "aria-hidden": "true",
            WaveDots { test_id: "user-wait-wave" }
        }
    }
}

/// The open room's host: 12px above the composer, across the conversation
/// column, taking no hits, under Latest.
#[component]
pub(crate) fn RoomWaitDock(delete_confirmation: bool, mobile_sheet: bool) -> Element {
    let (owner, reason) = use_host_state(delete_confirmation, mobile_sheet);
    rsx! {
        div { class: "user-wait-dock",
            div { class: "conversation-column px-3 md:px-5",
                UserWaitDots { surface: "room", owner, reason }
            }
        }
    }
}

/// The room history's clearance for the dock, after `bottom-sentinel`: no
/// row key, no anchor key, so neither the read rule nor reading positions
/// ever count it.
#[component]
pub(crate) fn RoomWaitSpacer(delete_confirmation: bool, mobile_sheet: bool) -> Element {
    let (owner, reason) = use_host_state(delete_confirmation, mobile_sheet);
    let active = owner && reason.is_some();
    rsx! {
        div {
            id: "user-wait-spacer",
            class: "user-wait-spacer",
            "data-testid": "user-wait-spacer",
            "data-active": if active { "true" } else { "false" },
            "aria-hidden": "true",
        }
    }
}

/// The Welcome screen's host, in a slot of fixed height below its text.
#[component]
pub(crate) fn WelcomeWaitSlot() -> Element {
    let (owner, reason) = use_host_state(false, false);
    rsx! {
        div { class: "user-wait-welcome-slot",
            UserWaitDots { surface: "welcome", owner, reason }
        }
    }
}

/// The one live region: announces a join, and stays quiet for room changes,
/// which repeat with every edit.
#[component]
pub(crate) fn UserWaitStatus() -> Element {
    let reason = use_user_wait_reason();
    let text = match reason {
        Some(UserWaitReason::JoiningRoom) => "Joining room",
        _ => "",
    };
    rsx! {
        div {
            id: "user-wait-status",
            "data-testid": "user-wait-status",
            role: "status",
            "aria-live": "polite",
            class: "sr-only",
            "{text}"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_show_only_while_connected_and_joining_comes_first() {
        use UserWaitReason::*;
        assert_eq!(reason(false, true, true), None);
        assert_eq!(reason(true, true, true), Some(JoiningRoom));
        assert_eq!(reason(true, false, true), Some(SendingRoomChange));
        assert_eq!(reason(true, false, false), None);
    }
}
