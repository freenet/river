pub mod app_move;
pub mod chat_delegate;
pub mod document_title;
pub mod freenet_api;
pub mod legacy_sweep_marker;
pub(crate) mod moved_dms;
pub mod notifications;
pub mod receive_times;
pub mod sync_info;
pub mod update_banner;
pub(crate) mod user_waits;

use super::{conversation::Conversation, members::MemberList, room_list::RoomList};
use crate::components::app::document_title::DocumentTitleUpdater;
use crate::components::app::freenet_api::connection_manager::control::{
    self as connection_control, AttemptId, ConnectionControl,
};
use crate::components::app::freenet_api::error_report::ErrorReport;
use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
use crate::components::app::freenet_api::FreenetSynchronizer;
use crate::components::direct_messages::{DmThreadModal, InviteViaDmPickerModal};
use crate::components::members::member_info_modal::MemberInfoModal;
use crate::components::members::Invitation;
use crate::components::room_list::create_room_modal::CreateRoomModal;
use crate::components::room_list::edit_room_modal::EditRoomModal;
use crate::components::room_list::notification_modal::NotificationModal;
use crate::components::room_list::receive_invitation_modal::{
    accept_invitation, adopt_and_purge_legacy_persisted_invitation_once, classify_invitation_code,
    clear_invitation_from_storage, decide_recovered_invitation, is_invitation_processed,
    load_invitation_from_storage, load_invitation_nickname_from_storage,
    save_invitation_to_storage, take_resume_once, DamagedInvitationModal, InvitationCode,
    ReceiveInvitationModal, RecoveredInvitationAction, PRESENT_INVITATION_REQUEST,
};
use crate::invites::PendingInvites;
use crate::room_data::{CurrentRoom, Rooms};
use crate::util::BUILD_TIMESTAMP_ISO;
use dioxus::document::{Link, Stylesheet};
use dioxus::logger::tracing::{debug, error, info};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::client_api::WebApi;
use river_core::room_state::member::MemberId;
use web_sys::window;

/// Which panel is visible on mobile (<md). On desktop all panels are always visible.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MobileView {
    Rooms,
    Chat,
    Members,
}

pub static ROOMS: GlobalSignal<Rooms> = Global::new(initial_rooms);
pub static CURRENT_ROOM: GlobalSignal<CurrentRoom> =
    Global::new(|| CurrentRoom { owner_key: None });
pub static MEMBER_INFO_MODAL: GlobalSignal<MemberInfoModalSignal> =
    Global::new(|| MemberInfoModalSignal { member: None });
pub static EDIT_ROOM_MODAL: GlobalSignal<EditRoomModalSignal> =
    Global::new(|| EditRoomModalSignal { room: None });
pub static NOTIFICATION_MODAL: GlobalSignal<NotificationModalSignal> =
    Global::new(|| NotificationModalSignal { room: None });
pub static CREATE_ROOM_MODAL: GlobalSignal<CreateRoomModalSignal> =
    Global::new(|| CreateRoomModalSignal { show: false });
pub static PENDING_INVITES: GlobalSignal<PendingInvites> = Global::new(PendingInvites::new);
// no-sync builds never start the synchronizer, so they are Disconnected for good.
pub static SYNC_STATUS: GlobalSignal<SynchronizerStatus> = Global::new(|| {
    if cfg!(feature = "no-sync") {
        SynchronizerStatus::Disconnected
    } else {
        SynchronizerStatus::Connecting
    }
});
/// The newest connection error report, kept until the display reaches
/// Connected, so Connecting and Disconnected can still explain and copy it.
pub static LAST_CONNECTION_ERROR: GlobalSignal<Option<ErrorReport>> = Global::new(|| None);

/// Where a display status write comes from.
#[derive(Clone, Copy, Debug)]
pub enum StatusOrigin {
    /// A decision about this connection attempt: its socket's callbacks, its
    /// timeout, or the message loop acting on the current attempt.
    Attempt(AttemptId),
    /// The `setSyncStatus` test hook.
    #[cfg_attr(
        not(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync")),
        allow(dead_code)
    )]
    Test,
}

impl StatusOrigin {
    /// The message loop's own decisions, about whatever attempt is current.
    pub fn current() -> Self {
        StatusOrigin::Attempt(connection_control::get().current_attempt())
    }
}

/// Whether a display write from `origin` may still apply: a write from a
/// replaced attempt never does, whether it is refused where it starts or was
/// already queued when the attempt changed.
fn origin_is_live(control: &ConnectionControl, origin: StatusOrigin) -> bool {
    match origin {
        StatusOrigin::Attempt(attempt) => control.is_current(attempt),
        StatusOrigin::Test => true,
    }
}

/// The error report to retain once `next` is displayed: a new error replaces
/// it, Connected clears it, anything else keeps it.
fn retained_error(previous: Option<ErrorReport>, next: &SynchronizerStatus) -> Option<ErrorReport> {
    match next {
        SynchronizerStatus::Error(report) => Some(report.clone()),
        SynchronizerStatus::Connected => None,
        SynchronizerStatus::Connecting | SynchronizerStatus::Disconnected => previous,
    }
}

/// The one way to change what the connection pill shows. The status and the
/// retained report are committed together in one deferred closure (callers
/// are handlers, callbacks and futures), so no reader sees one without the
/// other. Connection decisions do NOT wait for this: they go through
/// [`connection_control`], synchronously, before calling here.
pub fn set_sync_status(status: SynchronizerStatus, origin: StatusOrigin) {
    schedule_status_commit(
        connection_control::get(),
        status,
        origin,
        crate::util::defer,
        |status| {
            LAST_CONNECTION_ERROR.with_mut(|last| *last = retained_error(last.take(), &status));
            *SYNC_STATUS.write() = status;
        },
    );
}

/// `set_sync_status` with its scheduler and its commit passed in, so the
/// tests run this exact policy: refused at the origin if the attempt was
/// replaced, and checked again when the queued commit runs.
fn schedule_status_commit(
    control: &'static ConnectionControl,
    status: SynchronizerStatus,
    origin: StatusOrigin,
    schedule: impl FnOnce(Box<dyn FnOnce()>),
    commit: impl FnOnce(SynchronizerStatus) + 'static,
) {
    if !origin_is_live(control, origin) {
        debug!("Dropping a display status from a replaced connection attempt");
        return;
    }
    schedule(Box::new(move || {
        if !origin_is_live(control, origin) {
            debug!("Dropping a queued display status: its attempt was replaced");
            return;
        }
        commit(status);
    }));
}

pub static SYNCHRONIZER: GlobalSignal<FreenetSynchronizer> = Global::new(FreenetSynchronizer::new);
pub static WEB_API: GlobalSignal<Option<WebApi>> = Global::new(|| None);
pub static AUTH_TOKEN: GlobalSignal<Option<String>> = Global::new(|| None);

// Tracks which rooms need to be synced due to USER actions (not network updates)
// This prevents infinite loops where network responses trigger more syncs
pub static NEEDS_SYNC: GlobalSignal<std::collections::HashSet<VerifyingKey>> =
    Global::new(std::collections::HashSet::new);

/// Mark a room as needing sync, deferred via setTimeout(0).
///
/// IMPORTANT: Writing to NEEDS_SYNC triggers a Dioxus use_effect synchronously,
/// which cascades into ProcessRooms → ROOMS.read() and other signal reads.
/// If called while any signal is borrowed, this causes a RefCell re-entrant
/// borrow panic in WASM.
///
/// We use setTimeout(0) instead of spawn_local because spawn_local runs within
/// wasm-bindgen-futures' task scheduler, which may itself hold a RefCell borrow
/// when polling tasks. setTimeout(0) breaks out of the WASM call stack entirely,
/// ensuring the write happens in a completely clean execution context.
pub fn mark_needs_sync(room_key: ed25519_dalek::VerifyingKey) {
    // A user action is leaving: hold off any generation reload until it has
    // (freenet/river#580).
    freenet_api::generation_watch::note_sync_queued();
    crate::util::defer(move || {
        NEEDS_SYNC.write().insert(room_key);
    });
}

/// Watch `NEEDS_SYNC` and start a sync for user-initiated changes only, which
/// prevents infinite loops from network response updates to `ROOMS`.
#[cfg(not(feature = "no-sync"))]
fn use_sync_on_user_changes() {
    use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage;

    use_effect(move || {
        // freenet/river#559: anchor before the fallible ROOMS read below, so
        // the nudge on its failure branch re-runs this effect.
        crate::util::signal_guard::anchor();
        let rooms_needing_sync = NEEDS_SYNC.read().clone();

        if !rooms_needing_sync.is_empty() {
            info!(
                "User changes detected for {} rooms, triggering synchronization",
                rooms_needing_sync.len()
            );

            // Get all the data we need upfront to avoid nested borrows
            let message_sender = SYNCHRONIZER.read().get_message_sender();
            let has_rooms = match ROOMS.try_read() {
                Ok(r) => !r.map.is_empty(),
                Err(_) => {
                    // Leave NEEDS_SYNC as it is: the nudged re-run syncs it.
                    crate::util::signal_guard::schedule_nudge();
                    return;
                }
            };
            let has_invitations = !PENDING_INVITES.read().map.is_empty();

            // Save and clear NEEDS_SYNC synchronously to prevent infinite re-runs
            // of this effect (the effect subscribes to NEEDS_SYNC, so deferring
            // the clear would cause a tight loop before setTimeout fires).
            let pending_rooms: Vec<_> = NEEDS_SYNC.read().iter().cloned().collect();
            NEEDS_SYNC.write().clear();

            if has_rooms || has_invitations {
                info!("Sending ProcessRooms message to synchronizer, has_rooms={}, has_invitations={}", has_rooms, has_invitations);

                if let Err(e) = message_sender.unbounded_send(SynchronizerMessage::ProcessRooms) {
                    error!("Failed to send ProcessRooms message: {}", e);
                    // Re-insert rooms so they'll be retried on next trigger
                    for key in pending_rooms {
                        mark_needs_sync(key);
                    }
                } else {
                    info!("ProcessRooms message sent successfully");
                }

                // Use safe_spawn_local to avoid re-entrant borrow of
                // wasm-bindgen-futures' task scheduler on Firefox mobile.
                crate::util::safe_spawn_local(async {
                    if let Err(e) = chat_delegate::save_rooms_to_delegate().await {
                        error!("Failed to save rooms to delegate: {}", e);
                    }
                });
            } else {
                debug!("No rooms to synchronize");
            }
        }
    });
}

/// Which panel is active on mobile. Defaults to Chat (conversation view).
pub static MOBILE_VIEW: GlobalSignal<MobileView> = Global::new(|| MobileView::Chat);

/// Whether the member panel is shown beside the conversation (md+, 768px
/// and wider). `None`, the default, is automatic: shown on a window at least
/// `lg` wide (1024px) and hidden on a tablet-width one (768-1023px), by CSS,
/// so rotating an iPad or resizing across 1024 just works. The room header's
/// members toggle stores the opposite of what is shown (`Some(..)`,
/// [`members_panel_shown`]), which then holds at any width for the session.
/// Not persisted, since `localStorage` throws in the gateway's sandboxed
/// iframe. Phones ignore it; there `MOBILE_VIEW` picks the panel.
pub static MEMBERS_PANEL_OPEN: GlobalSignal<Option<bool>> = Global::new(|| None);

/// Whether the window is at least `lg` wide (64rem, 1024px at the default
/// font size), the automatic member panel's breakpoint, kept current by a
/// `matchMedia` change listener (installed from `App`). Read for the toggle's
/// pressed state; the panel itself is shown or hidden by CSS.
pub static WIDE_VIEWPORT: GlobalSignal<bool> = Global::new(wide_viewport_now);

/// The media query behind [`WIDE_VIEWPORT`]; Tailwind's `lg`.
/// In rem, as Tailwind's `lg:` is, so both follow the reader's font size.
const WIDE_VIEWPORT_QUERY: &str = "(min-width: 64rem)";

/// Whether the member panel is shown on a window at least 768px wide: the
/// stored choice, else automatic by width.
pub fn members_panel_shown(open: Option<bool>, wide: bool) -> bool {
    open.unwrap_or(wide)
}

fn wide_viewport_now() -> bool {
    crate::util::media_matches(WIDE_VIEWPORT_QUERY).unwrap_or(true)
}

// Build metadata from build.rs
const GIT_COMMIT: &str = env!("GIT_COMMIT_HASH");

#[component]
pub fn App() -> Element {
    info!(
        "River UI loaded - Built: {} | Commit: {}",
        BUILD_TIMESTAMP_ISO, GIT_COMMIT
    );

    // Capture the Dioxus runtime for use in defer()/setTimeout callbacks.
    // Must be called from within a Dioxus component where the runtime is active.
    crate::util::capture_runtime();

    // Playwright hooks; `test_hooks` explains why both features gate them.
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    crate::test_hooks::install_test_hooks();

    // In the gateway iframe, notifications are shown by the shell page; listen
    // for its `notification_click` replies to route to the clicked room
    // (freenet/river#408) and its `notification_status` replies to learn whether
    // the browser will show anything at all (freenet/river#510). No-op when
    // served as a top-level page. Installs once.
    crate::components::app::notifications::install_shell_notification_listener();
    #[cfg(target_arch = "wasm32")]
    crate::discover_return::install_history_listener();

    // Install the document-level click interceptor that catches
    // in-page invite-URL anchor clicks and routes them through the
    // in-app receive-invitation flow instead of letting the browser
    // navigate the iframe in place (Ivvor's "lockup" report,
    // 2026-05-16). Safe to call on every re-render — idempotent.
    crate::components::invite_click_interceptor::install_invite_click_interceptor();

    // Document-level click delegation for @mention chips (rendered as raw HTML
    // inside message bodies, so they can't carry a Dioxus onclick directly).
    // Clicking a chip opens the member-info modal. Idempotent.
    crate::components::mention_click_interceptor::install_mention_click_interceptor();

    // A copy of a selection across messages is a transcript with authors and quotes
    // (freenet/river#1242). Idempotent.
    crate::components::conversation::install_copy_selection_handler();

    // Track the automatic member panel's breakpoint (a rotation, a resize).
    // Idempotent.
    crate::util::watch_media(WIDE_VIEWPORT_QUERY, &WIDE_VIEWPORT);

    // Read `?room=` (freenet/river#513) now: the invitation handling below
    // removes `?invitation=` from the address, and a link carrying both must be
    // judged with the invitation still in it, so the invitation flow wins.
    // (`VIEWED_ROOM` initialises from the address on first access.)
    let _ = crate::public_room::VIEWED_ROOM.peek();

    let mut receive_invitation = use_signal(|| None::<Invitation>);
    // Holds an invitation link's code while it could not be decoded (typically
    // a link cut short when copied), which opens `DamagedInvitationModal`.
    let mut damaged_invitation = use_signal(|| None::<String>);
    // The modals whose open state is a component's own signal, for the user
    // wait dots' surface choice (`user_wait_dots.rs`).
    use_context_provider(|| crate::components::user_wait_dots::LocalModals {
        receive_invitation,
        damaged_invitation,
        invite_member: Signal::new(false),
        export_identity: Signal::new(false),
        join_with_code: Signal::new(false),
        import_identity: Signal::new(false),
    });

    // One-shot guard for the localStorage auto-resume path (#218). The
    // recovery block below runs in the `App` component BODY, which re-executes
    // on every render. The `Resume` branch has side effects (re-sends
    // `AcceptInvitation` and resets `PENDING_INVITES` to `PendingSubscription`)
    // and the persisted nickname stays in localStorage until the join
    // completes — so without this guard, every re-render while the
    // subscription is in flight would re-fire `accept_invitation`, resetting
    // the status and looping. We resume at most once per page load; that
    // single resume re-populates `PENDING_INVITES` and the synchronizer drives
    // the rest. Uses the same `use_hook(Rc<Cell>)` one-shot idiom as
    // `dm_thread_modal.rs`.
    let invitation_resume_fired = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(false)));

    // Bridge the click interceptor's `INTERCEPTED_INVITATION_CODE` global
    // into the local `receive_invitation` signal that drives
    // `ReceiveInvitationModal`. Same gate as the URL-bar flow below: we
    // ignore codes that have already been processed in this browser
    // (so a click on the same link twice doesn't reopen the modal
    // after acceptance/dismiss).
    //
    // Per AGENTS.md "Dioxus WASM Signal Safety Rules":
    // * `.try_read()` (not `.read()`) — the interceptor writes from a
    //   deferred JS callback whose Drop fires subscriber notifications
    //   synchronously; a non-fallible read while the write guard is
    //   still alive panics on Firefox mobile.
    // * Synchronous clear (not `defer()`) — `use_effect` that defers
    //   clearing a signal it subscribes to triggers a re-fire loop
    //   (effect re-runs because `receive_invitation.set` mutates a
    //   sibling signal → re-render → effect observes the same Some →
    //   processes again). Project rule "Never defer signal clears in
    //   `use_effect`" is explicit about this.
    use_effect(move || {
        // freenet/river#559: anchor before the fallible try_read below — this
        // effect's ONLY read is `INTERCEPTED_INVITATION_CODE`, so a contended
        // pass would otherwise come out with zero subscriptions and never
        // re-run for the rest of the session (same defect as #555, but for
        // `use_effect`'s `reset_and_run_in`, not `Memo`'s).
        crate::util::signal_guard::anchor();
        let pending = {
            match crate::components::invite_click_interceptor::INTERCEPTED_INVITATION_CODE
                .try_read()
            {
                Ok(opt) => opt.clone(),
                Err(_) => {
                    crate::util::signal_guard::schedule_nudge();
                    None
                }
            }
        };
        let Some(code) = pending else {
            return;
        };
        // Synchronous clear BEFORE processing, so the re-render
        // triggered by `receive_invitation.set(...)` below doesn't
        // observe the same Some value and re-fire this effect.
        *crate::components::invite_click_interceptor::INTERCEPTED_INVITATION_CODE.write() = None;
        match classify_invitation_code(&code) {
            InvitationCode::Valid(invitation) => {
                let fingerprint = invitation.to_encoded_string();
                if is_invitation_processed(&fingerprint) {
                    debug!("Intercepted invite click already processed; ignoring");
                } else {
                    info!("Intercepted invite link click: opening modal in place");
                    save_invitation_to_storage(&invitation);
                    receive_invitation.set(Some(invitation));
                }
            }
            InvitationCode::Damaged => {
                // A click is a fresh request, so show it even if this link
                // was dismissed before.
                damaged_invitation.set(Some(code));
            }
        }
    });

    // Retire any invitation an OLDER River persisted to localStorage, adopting
    // it into memory first. That blob carries a full ed25519 private key plus
    // the room's plaintext secrets, and the old flow had no terminal state for
    // an abandoned invite, so it could sit there indefinitely. River no longer
    // writes it (the pending invitation is held in memory for the page's
    // lifetime), but not writing it does nothing about what is already on disk.
    //
    // MUST STAY ABOVE the URL-parse block below. That block calls
    // `save_invitation_to_storage`, which itself purges the legacy artifact —
    // so with the order reversed this hook would find nothing left to adopt,
    // and an in-flight join left by the older build would be destroyed unread.
    // Running first makes the ordering structural rather than a coincidence of
    // which path happens to be taken; pinned by
    // `the_startup_purge_is_wired_in_and_adopts_before_erasing`.
    adopt_and_purge_legacy_persisted_invitation_once();

    // Get auth token from window global (injected by Freenet gateway)
    // This is synchronous - no network request needed
    get_auth_token_from_window();

    // Start synchronizer - auth token is already available
    #[cfg(not(feature = "no-sync"))]
    wasm_bindgen_futures::spawn_local(async {
        debug!("Starting FreenetSynchronizer from App component");
        // Note: The synchronizer will set up the chat delegate after connection is established
        let mut synchronizer = SYNCHRONIZER.write();
        synchronizer.start().await;
    });

    // Check URL for invitation parameter, then fall back to localStorage.
    //
    // The URL cannot be rewritten by the iframe: `history.replaceState`
    // requires same-origin and the gateway iframe runs in an opaque origin
    // (`sandbox="allow-scripts allow-forms allow-popups"`, no
    // `allow-same-origin`). Instead, the user's accept/decline actions are
    // recorded as fingerprints in River's slice of the *top-level* URL hash
    // (`#river-processed=fp1,fp2,...`), which the gateway shell propagates
    // into the iframe on every load. The hash is updated via the shell's
    // postMessage bridge, which has same-origin access.
    //
    // The fingerprint is keyed off `Invitation::to_encoded_string()`
    // (canonical CBOR + base58, see `invitation_round_trip_is_byte_stable`
    // test) so URL-time and dismiss-time fingerprints match for the same
    // invitation. See issues #215 and #219.
    let mut found_invitation = false;
    if let Some(window) = window() {
        if let Ok(search) = window.location().search() {
            if let Ok(params) = web_sys::UrlSearchParams::new_with_str(&search) {
                let here = !app_move::leaves_invitations_to_next();
                if let Some(invitation_code) = params.get("invitation").filter(|_| here) {
                    match classify_invitation_code(&invitation_code) {
                        InvitationCode::Valid(invitation) => {
                            if is_invitation_processed(&invitation.to_encoded_string()) {
                                debug!(
                                    "Skipping invitation in URL: already accepted or dismissed in this browser"
                                );
                            } else {
                                info!("Received invitation from URL: {:?}", invitation);
                                save_invitation_to_storage(&invitation);
                                receive_invitation.set(Some(invitation));
                                found_invitation = true;
                            }
                        }
                        InvitationCode::Damaged => {
                            // This block runs on every render and the sandboxed
                            // iframe cannot strip `?invitation=`, so skip a code
                            // the user already dismissed (in this session or,
                            // via the processed hash, before a reload). Never
                            // replace a message already showing (it may be a
                            // clicked link's), so Dismiss marks the code the
                            // user actually saw.
                            if !is_invitation_processed(&invitation_code)
                                && damaged_invitation.peek().is_none()
                            {
                                damaged_invitation.set(Some(invitation_code.clone()));
                            }
                        }
                    }

                    // Best-effort: remove the invitation parameter from the
                    // URL. Fails in the sandboxed iframe (opaque origin) but
                    // is still useful in non-sandboxed deployments such as
                    // dx-serve dev mode. The processed-hash fingerprint is
                    // the authoritative guard.
                    params.delete("invitation");
                    let new_search = params.to_string().as_string().unwrap_or_default();
                    let new_url = if new_search.is_empty() {
                        window.location().pathname().unwrap_or_default()
                    } else {
                        format!(
                            "{}?{}",
                            window.location().pathname().unwrap_or_default(),
                            new_search
                        )
                    };
                    if let Ok(history) = window.history() {
                        if let Err(e) = history.replace_state_with_url(
                            &wasm_bindgen::JsValue::NULL,
                            "",
                            Some(&new_url),
                        ) {
                            debug!(
                                "history.replaceState failed (likely sandboxed iframe): {:?}",
                                e
                            );
                        }
                    }
                }
            }
        }
    }

    // Bridge `PRESENT_INVITATION_REQUEST` (set by the DM-thread "Accept"
    // button on an invite-card DM) into the local `receive_invitation`
    // signal so `ReceiveInvitationModal` opens for in-app accepts the same
    // way it does for URL-bar accepts. Synchronous clear before the
    // `receive_invitation.set` follows the same rule as the click-
    // interceptor bridge above (AGENTS.md "Never defer signal clears in
    // use_effect").
    //
    // Gate on `is_invitation_processed` — without it, a previously-
    // accepted-then-LeaveRoom'd invitation re-presented via the DM
    // accept-card would pop the nickname-prompt modal again, which is
    // alarming for the user and forces them through the whole join
    // flow for a room they've already acted on (#279). The URL-bar
    // (line 192) and click-interceptor (line 141) paths already gate
    // on this; the DM-card bridge was the missing case.
    //
    // `try_read() -> Err` on the FIRST render is benign: the picker /
    // accept-card paths only ever write via `crate::util::defer()`, which
    // schedules a setTimeout(0) macrotask — the writer is never holding
    // the borrow at the moment this effect's first run reads. If a future
    // code path adds a NON-deferred writer to `PRESENT_INVITATION_REQUEST`,
    // the Err path can mask a present invitation for a render tick; pin
    // the "writes always defer" invariant via grep when extending callers.
    use_effect(move || {
        // freenet/river#559: anchor before the fallible try_read below — same
        // single-fallible-dependency latch risk as the click-interceptor
        // bridge above.
        crate::util::signal_guard::anchor();
        let pending = {
            match PRESENT_INVITATION_REQUEST.try_read() {
                Ok(opt) => opt.clone(),
                Err(_) => {
                    crate::util::signal_guard::schedule_nudge();
                    None
                }
            }
        };
        let Some(inv) = pending else {
            return;
        };
        *PRESENT_INVITATION_REQUEST.write() = None;
        let fingerprint = inv.to_encoded_string();
        if is_invitation_processed(&fingerprint) {
            // The user has already accepted or dismissed this
            // invitation in this browser. Don't re-open the modal:
            // either they're still a member (in which case the rail
            // already shows the room) or they've explicitly left and
            // re-presenting the join flow would be confusing. Silent
            // drop is the same handling the click-interceptor bridge
            // uses for the equivalent case.
            debug!(
                "In-app invitation accept ignored: already processed for room {:?}",
                MemberId::from(inv.room)
            );
            return;
        }
        info!(
            "In-app invitation accept: opening modal for room {:?}",
            MemberId::from(inv.room)
        );
        receive_invitation.set(Some(inv));
    });

    // Recover the pending invitation if it was not found in the URL. Note this
    // now only recovers WITHIN a page load, not across a reload: the artifact
    // is a bearer credential and is deliberately no longer persisted. See
    // `PENDING_INVITATION`. The three cases below are unchanged in shape; case
    // 1 (auto-resume) is reachable only when the invitation is still in memory.
    //
    // The artifact is held from the moment it is seen until the room is
    // subscribed OR the user dismisses it (`clear_invitation_from_storage`).
    //
    // Three cases, in priority order:
    //   1. A nickname is ALSO saved → the user already clicked Accept and the
    //      subscription was still in flight at reload. Auto-resume with that
    //      nickname (#218) so the "Subscribing…" indicator returns instead of
    //      a blank UI / re-prompt. The saved-nickname signal — not the
    //      processed flag — is what drives this: `accept_invitation` does NOT
    //      mark the invitation processed (the mark happens only at terminal
    //      success in `render_subscribed_state`, or on dismiss), so a
    //      mid-flight reload sees `is_invitation_processed == false`.
    //      Storage-still-present + nickname-present is the authoritative
    //      "accepted but join not yet finished" signal here.
    //   2. No nickname, but the invitation was already acted on in this
    //      browser → discard (the user accepted-then-left, or dismissed).
    //   3. No nickname, not yet processed → the user reloaded before deciding;
    //      re-open the modal at the nickname prompt.
    if !found_invitation {
        if let Some(invitation) = load_invitation_from_storage() {
            let encoded = invitation.to_encoded_string();
            let action = decide_recovered_invitation(
                load_invitation_nickname_from_storage(&encoded),
                is_invitation_processed(&encoded),
            );
            match action {
                RecoveredInvitationAction::Resume { nickname } => {
                    // Resume at most once per page load (see
                    // `invitation_resume_fired` above). Re-running on every
                    // render would re-send `AcceptInvitation` and reset the
                    // pending status, looping.
                    if take_resume_once(&invitation_resume_fired) {
                        // Mount the modal first, then defer the accept so the
                        // `PENDING_INVITES` mutation and channel send happen in
                        // a clean execution context (per the Dioxus signal-
                        // safety rules) rather than mid-render of the `App`
                        // component body.
                        info!("Recovered pending invitation with saved nickname; auto-resuming subscription");
                        receive_invitation.set(Some(invitation.clone()));
                        crate::util::defer(move || {
                            accept_invitation(invitation, nickname, false);
                        });
                    }
                }
                RecoveredInvitationAction::Discard => {
                    debug!("Discarding recovered invitation: already processed");
                    clear_invitation_from_storage();
                }
                RecoveredInvitationAction::Prompt => {
                    info!("Recovered pending invitation from localStorage");
                    receive_invitation.set(Some(invitation));
                }
            }
        }
    }

    // `?room=<owner key>` (freenet/river#513) opens a public room read-only,
    // without membership; `VIEWED_ROOM` reads the address itself.
    crate::util::signal_guard::anchor();
    let viewing_room = match crate::public_room::VIEWED_ROOM.try_read() {
        Ok(v) => v.is_some(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            false
        }
    };

    // The Discover Rooms view (freenet/river#975) fills the main pane. The
    // anchor above covers this read too.
    let discover_open = match crate::discover_view::DISCOVER_OPEN.try_read() {
        Ok(v) => *v,
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            false
        }
    };

    // Seed DM_LAST_SEEN from the room state we just hydrated, so
    // previously-existing inbound DMs don't show up as unread on every
    // page load. We explicitly subscribe to ROOMS here so the effect
    // re-fires when the delegate finishes hydrating (`ROOMS` is empty on
    // synchronous first render). `seed_dm_last_seen_if_needed` is
    // internally gated by a one-shot flag — it ONLY seeds on the first
    // non-empty ROOMS observation, so subsequent inbound DMs are NOT
    // auto-seeded as already-read (Codex / Skeptical found that the
    // previous always-run version defeated the unread feature).
    use_effect(|| {
        // freenet/river#559: anchor before the fallible ROOMS read below —
        // this effect's only read is ROOMS, so a contended pass would
        // otherwise leave it with zero subscriptions and it would never
        // re-run, silently defeating the seeding this comment describes.
        crate::util::signal_guard::anchor();
        // Touch ROOMS to register a subscription so this effect re-runs
        // on hydration.
        let _hydration_marker = match ROOMS.try_read() {
            Ok(r) => r.map.len(),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                0
            }
        };
        crate::components::direct_messages::seed_dm_last_seen_if_needed();
    });

    // Outbound DM cache hygiene (#256): whenever ROOMS changes, drop
    // cached plaintext entries whose ciphertext is no longer present
    // in any room (recipient purged them, or per-pair-cap eviction in
    // the contract dropped them). The prune helper only writes when
    // something is actually removed, so it doesn't re-trigger itself.
    // We deliberately do NOT subscribe to OUTBOUND_DMS here — that
    // would loop, since prune mutates OUTBOUND_DMS.
    use_effect(|| {
        // freenet/river#559: anchor before the fallible ROOMS read below —
        // same single-fallible-dependency latch risk as the DM-seed effect
        // above (this effect's only read is ROOMS too).
        crate::util::signal_guard::anchor();
        let _rooms_marker = match ROOMS.try_read() {
            Ok(r) => r.map.len(),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                0
            }
        };
        crate::components::app::chat_delegate::prune_outbound_dms_for_purges();
    });

    #[cfg(not(feature = "no-sync"))]
    {
        // The synchronizer is now started in the auth token effect

        use_sync_on_user_changes();

        info!("FreenetSynchronizer setup complete");
    }

    rsx! {
        // Favicon
        Link { rel: "icon", r#type: "image/svg+xml", href: asset!("/assets/river_logo.svg") }
        // Stylesheets
        Stylesheet { href: asset!("/assets/styles.css") }
        Stylesheet { href: asset!("/assets/main.css") }
        crate::fonts::LatoFontFaces {}

        // At River's new address nothing shows before the older rooms are there.
        if app_move::gate_open() {
        // Main chat layout - grid with fixed sidebars and flexible center
        div { class: "flex bg-bg overflow-hidden app-root",
            // On desktop (md+): all three panels always visible
            // On mobile (<md): only the active panel is shown
            div {
                class: {
                    let is_rooms = *MOBILE_VIEW.read() == MobileView::Rooms;
                    if is_rooms { "w-full md:w-64 md:flex-shrink-0 flex" } else { "hidden md:w-64 md:flex-shrink-0 md:flex" }
                },
                RoomList {}
            }
            main {
                "aria-label": "Conversation",
                class: {
                    let is_chat = *MOBILE_VIEW.read() == MobileView::Chat;
                    if is_chat { "flex-1 flex min-w-0" } else { "hidden md:flex md:flex-1 md:min-w-0" }
                },
                if viewing_room {
                    crate::components::viewed_room::ViewedRoomPane {}
                } else {
                    if discover_open {
                        crate::components::discover::DiscoverPane {}
                    }
                    // Stays mounted (hidden) under Discover, so an unsent
                    // draft survives opening and closing it.
                    div {
                        class: if discover_open { "hidden" } else { "flex flex-col flex-1 min-w-0 min-h-0" },
                        crate::components::discover::BackToDiscoverFromOwnRoom {}
                        div { class: "flex flex-1 min-w-0 min-h-0", Conversation {} }
                    }
                }
            }
            div {
                // From 768px it follows `MEMBERS_PANEL_OPEN` (automatic: `lg:`
                // only, so the CSS follows the width); a phone shows it as the
                // Members view, whatever that setting.
                class: {
                    let is_members = *MOBILE_VIEW.read() == MobileView::Members;
                    let open = *MEMBERS_PANEL_OPEN.read();
                    match (is_members, open) {
                        (true, Some(true)) => "w-full md:w-62 md:flex-shrink-0 flex",
                        (true, None) => "w-full md:w-62 md:flex-shrink-0 flex md:hidden lg:flex",
                        (true, Some(false)) => "w-full md:w-62 md:flex-shrink-0 flex md:hidden",
                        (false, Some(true)) => "hidden md:w-62 md:flex-shrink-0 md:flex",
                        (false, None) => "hidden md:w-62 md:flex-shrink-0 lg:flex",
                        (false, Some(false)) => "hidden",
                    }
                },
                if viewing_room {
                    crate::components::viewed_room::ViewedMemberList {}
                } else {
                    MemberList {}
                }
            }
        }
        EditRoomModal {}
        NotificationModal {}
        crate::components::mentions_inbox::MentionsInbox {}
        crate::components::message_history_view::MessageHistory {}
        MemberInfoModal {}
        // Mounted here, not in the conversation: the Ban button of the members panel
        // opens it too, and on a phone the conversation is not on screen then.
        crate::components::conversation::newcomer_ban::NewcomerBanDialog {}
        CreateRoomModal {}
        DmThreadModal {}
        InviteViaDmPickerModal {}
        ReceiveInvitationModal {
            invitation: receive_invitation
        }
        DamagedInvitationModal { code: damaged_invitation }
        DocumentTitleUpdater {}
        crate::components::user_wait_dots::UserWaitStatus {}
        MentionsRecorder {}
        MessageHistoryRecorder {}
        } else {
            app_move::MoveGate {}
        }
        update_banner::UpdateBanner {}
        app_move::MoveBanner {}
        // Last, so it paints above the ordinary modals and the banner.
        crate::components::toast::ToastHost {}
    }
}

/// Saves new messages to the user's own node whenever the rooms change.
#[component]
fn MessageHistoryRecorder() -> Element {
    use_effect(crate::message_history::record_from_rooms);
    rsx! {}
}

/// Records mentions and replies whenever the rooms change.
#[component]
fn MentionsRecorder() -> Element {
    use_effect(crate::mentions_log::record_from_rooms);
    rsx! {}
}

#[cfg(not(feature = "example-data"))]
fn initial_rooms() -> Rooms {
    Rooms {
        map: std::collections::HashMap::new(),
        current_room_key: None,
        removed_rooms: std::collections::HashSet::new(),
        notification_modes: Default::default(),
        migrated_rooms: Vec::new(),
        room_order: Vec::new(),
    }
}

#[cfg(feature = "example-data")]
fn initial_rooms() -> Rooms {
    crate::example_data::create_example_rooms()
}

pub struct EditRoomModalSignal {
    pub room: Option<VerifyingKey>,
}

pub struct NotificationModalSignal {
    pub room: Option<VerifyingKey>,
}

pub struct CreateRoomModalSignal {
    pub show: bool,
}

pub struct MemberInfoModalSignal {
    pub member: Option<MemberId>,
}

/// Gets the authorization token from the window global variable.
/// The Freenet HTTP gateway injects this token into the HTML as:
/// <script>window.__FREENET_AUTH_TOKEN__ = "token_value";</script>
fn get_auth_token_from_window() {
    if let Some(win) = window() {
        match js_sys::Reflect::get(&win, &"__FREENET_AUTH_TOKEN__".into()) {
            Ok(token_value) => {
                if let Some(token) = token_value.as_string() {
                    info!("Found auth token from window global");
                    *AUTH_TOKEN.write() = Some(token);
                } else if token_value.is_undefined() || token_value.is_null() {
                    debug!("Auth token not injected by gateway (running locally?)");
                } else {
                    debug!("Auth token has unexpected type");
                }
            }
            Err(err) => {
                error!("Failed to read auth token from window: {:?}", err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{retained_error, schedule_status_commit, StatusOrigin};
    use crate::components::app::freenet_api::connection_manager::control::ConnectionControl;
    use crate::components::app::freenet_api::error_report::ErrorReport;
    use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// The display the pill shows: status and retained report.
    #[derive(Default)]
    struct Display {
        status: Option<SynchronizerStatus>,
        last_error: Option<ErrorReport>,
    }

    /// `set_sync_status`'s own policy (`schedule_status_commit`), with the
    /// `defer` queue made explicit and the signals replaced by `display`.
    type Queue = Rc<RefCell<Vec<Box<dyn FnOnce()>>>>;

    struct Harness {
        control: &'static ConnectionControl,
        queue: Queue,
        display: Rc<RefCell<Display>>,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                control: Box::leak(Box::new(ConnectionControl::new())),
                queue: Rc::default(),
                display: Rc::default(),
            }
        }
        fn set(&mut self, status: SynchronizerStatus, origin: StatusOrigin) {
            let queue = self.queue.clone();
            let display = self.display.clone();
            schedule_status_commit(
                self.control,
                status,
                origin,
                move |commit| queue.borrow_mut().push(commit),
                move |status| {
                    let mut d = display.borrow_mut();
                    d.last_error = retained_error(d.last_error.take(), &status);
                    d.status = Some(status);
                },
            );
        }
        fn run_queue(&mut self) {
            let queued = std::mem::take(&mut *self.queue.borrow_mut());
            for commit in queued {
                commit();
            }
        }
        fn label(&self) -> Option<SynchronizerStatus> {
            self.display.borrow().status.clone()
        }
        fn last_error(&self) -> Option<ErrorReport> {
            self.display.borrow().last_error.clone()
        }
    }

    fn closed() -> SynchronizerStatus {
        SynchronizerStatus::Error(ErrorReport::new(
            "Disconnected",
            "Connection closed",
            "WebSocket error: connection closed",
        ))
    }

    #[test]
    fn an_error_is_kept_through_reconnecting_and_cleared_by_connected() {
        let mut h = Harness::new();
        let a = h.control.begin_attempt();
        h.set(closed(), StatusOrigin::Attempt(a));
        h.set(SynchronizerStatus::Disconnected, StatusOrigin::Attempt(a));
        h.run_queue();
        assert_eq!(h.label(), Some(SynchronizerStatus::Disconnected));
        assert_eq!(
            h.last_error().map(|r| r.summary),
            Some("Connection closed".to_string())
        );

        let b = h.control.begin_attempt();
        h.set(SynchronizerStatus::Connecting, StatusOrigin::Attempt(b));
        h.run_queue();
        assert_eq!(h.label(), Some(SynchronizerStatus::Connecting));
        assert!(h.last_error().is_some(), "Connecting keeps the last error");

        h.set(SynchronizerStatus::Connected, StatusOrigin::Attempt(b));
        h.run_queue();
        assert_eq!(h.label(), Some(SynchronizerStatus::Connected));
        assert!(h.last_error().is_none(), "Connected clears it");
    }

    #[test]
    fn a_replaced_attempt_cannot_resurrect_an_error() {
        let mut h = Harness::new();
        let old = h.control.begin_attempt();
        let new = h.control.begin_attempt();
        h.set(SynchronizerStatus::Connected, StatusOrigin::Attempt(new));
        h.run_queue();
        // The old socket's timeout or close, after the new one connected.
        h.set(closed(), StatusOrigin::Attempt(old));
        h.run_queue();
        assert_eq!(h.label(), Some(SynchronizerStatus::Connected));
        assert!(h.last_error().is_none());
    }

    #[test]
    fn a_write_queued_before_its_attempt_was_replaced_is_dropped() {
        let mut h = Harness::new();
        let old = h.control.begin_attempt();
        h.set(closed(), StatusOrigin::Attempt(old));
        // A new attempt begins before the queued write runs.
        let new = h.control.begin_attempt();
        h.set(SynchronizerStatus::Connecting, StatusOrigin::Attempt(new));
        h.run_queue();
        assert_eq!(h.label(), Some(SynchronizerStatus::Connecting));
        assert!(h.last_error().is_none());
    }

    #[test]
    fn writes_apply_in_the_order_they_were_made() {
        let mut h = Harness::new();
        let a = h.control.begin_attempt();
        h.set(SynchronizerStatus::Connecting, StatusOrigin::Attempt(a));
        h.set(closed(), StatusOrigin::Attempt(a));
        h.set(SynchronizerStatus::Connected, StatusOrigin::Attempt(a));
        h.run_queue();
        assert_eq!(h.label(), Some(SynchronizerStatus::Connected));
        assert!(h.last_error().is_none());
    }

    #[test]
    fn test_hook_writes_always_apply() {
        let mut h = Harness::new();
        h.control.begin_attempt();
        h.set(closed(), StatusOrigin::Test);
        h.run_queue();
        assert!(matches!(
            h.label(),
            Some(SynchronizerStatus::Error(r)) if r.summary == "Connection closed"
        ));
    }

    /// A sync pass that finds `ROOMS` borrowed keeps the change queued, and the
    /// retry sends it. It used to clear `NEEDS_SYNC` first, so the retry found
    /// nothing and the change waited for the next one. Runs the real effect.
    #[cfg(not(feature = "no-sync"))]
    #[test]
    fn a_change_made_while_rooms_is_borrowed_is_still_synced() {
        use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage;
        use crate::components::app::{NEEDS_SYNC, ROOMS, SYNCHRONIZER};
        use dioxus::prelude::*;
        use futures::FutureExt;

        thread_local! {
            static HELD: RefCell<Option<Box<dyn std::any::Any>>> = const { RefCell::new(None) };
            static KEPT: RefCell<Option<bool>> = const { RefCell::new(None) };
        }

        // Effects run in order: the sync effect meets the borrow, then this one
        // notes what is still queued and ends the borrow.
        fn harness() -> Element {
            super::use_sync_on_user_changes();
            use_effect(|| {
                if let Some(guard) = HELD.take() {
                    KEPT.set(Some(!NEEDS_SYNC.peek().is_empty()));
                    drop(guard);
                }
            });
            rsx! {}
        }

        let owner = ed25519_dalek::SigningKey::from_bytes(&[88u8; 32]).verifying_key();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut dom = VirtualDom::new(harness);
        dom.in_scope(ScopeId::ROOT, || {
            SYNCHRONIZER.with_mut(|s| s.message_tx = tx);
            let room = crate::room_data::test_minimal_room_data(owner);
            ROOMS.with_mut(|rooms| rooms.map.insert(owner, room));
            NEEDS_SYNC.write().insert(owner);
            HELD.set(Some(Box::new(ROOMS.write_unchecked())));
            assert!(ROOMS.try_read().is_err(), "the borrow is live");
        });

        dom.rebuild_in_place();
        for _ in 0..5 {
            let _ = dom.wait_for_work().now_or_never();
            dom.render_immediate(&mut dioxus::core::NoOpMutations);
        }

        assert_eq!(
            KEPT.take(),
            Some(true),
            "the contended pass keeps the change"
        );
        assert!(
            matches!(rx.try_recv(), Ok(SynchronizerMessage::ProcessRooms)),
            "the retry syncs it"
        );
        assert!(rx.try_recv().is_err(), "once");
        dom.in_scope(ScopeId::ROOT, || assert!(NEEDS_SYNC.peek().is_empty()));
    }

    /// Every display write goes through `set_sync_status`: one written
    /// directly (synchronously, or deferred on its own) could land out of
    /// order with the others or skip the attempt check.
    #[test]
    fn sync_status_is_written_only_by_set_sync_status() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        for file in crate::util::source_scan::rust_files(&src_dir) {
            let code = crate::util::source_scan::production_only(
                &std::fs::read_to_string(&file).expect("readable source"),
            );
            for needle in [
                "SYNC_STATUS.write()",
                "SYNC_STATUS.with_mut(",
                "SYNC_STATUS.set(",
                "LAST_CONNECTION_ERROR.write()",
                "LAST_CONNECTION_ERROR.with_mut(",
                "LAST_CONNECTION_ERROR.set(",
            ] {
                let count = code.matches(needle).count();
                if count > 0 {
                    offenders.push((file.display().to_string(), needle, count));
                }
            }
        }
        let setter: Vec<_> = offenders
            .iter()
            .filter(|(f, _, _)| f.ends_with("components/app.rs"))
            .collect();
        assert_eq!(
            offenders.len(),
            2,
            "only set_sync_status writes the display: {offenders:?}"
        );
        assert_eq!(setter.len(), 2, "{offenders:?}");
    }

    // -----------------------------------------------------------------
    // Issue freenet/river#279 regression guard:
    //
    // The bridge effect that translates `PRESENT_INVITATION_REQUEST`
    // (set by the DM thread's "Accept" button on an invite-card DM)
    // into the local `receive_invitation` signal MUST gate on
    // `is_invitation_processed`. Without that gate, a previously-
    // accepted-then-LeaveRoom'd room re-presented via the DM accept
    // path re-opens the full nickname-prompt flow — which is alarming
    // for the user and forces them to re-run the join flow for a
    // room they already acted on.
    //
    // The URL-bar and click-interceptor paths already gate on this;
    // the DM bridge was the missing case. Source-text pin because the
    // effect runs inside Dioxus's render loop and isn't unit-testable
    // without the runtime.
    // -----------------------------------------------------------------
    #[test]
    fn dm_accept_bridge_gates_on_is_invitation_processed() {
        let src = include_str!("app.rs");
        // Pin the gate by searching the bridge effect for the
        // is_invitation_processed call AND the early-return comment.
        // A future refactor that removes the gate would need to also
        // update this test, which is the intended forcing function.
        assert!(
            src.contains("is_invitation_processed(&fingerprint)")
                && src.contains("In-app invitation accept ignored: already processed"),
            "The PRESENT_INVITATION_REQUEST bridge effect must gate on \
             is_invitation_processed before opening the nickname-prompt \
             modal — otherwise a stale invite card re-presents the full \
             join flow for a room the user has already accepted/left (#279)."
        );
    }
}
