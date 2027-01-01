pub(crate) mod create_room_modal;
pub(crate) mod dm_rail_section;
pub(crate) mod edit_room_modal;
pub(crate) mod invite_qr_scan;
pub(crate) mod join_with_code_modal;
pub(crate) mod notification_modal;
pub(crate) mod receive_invitation_modal;
pub(crate) mod room_name_field;

use crate::components::app::app_move::{self, FirstAddressLink};
use crate::components::app::chat_delegate::{
    retry_rooms_load, save_rooms_to_delegate, RoomsLoadState, ROOMS_LOAD_STATE,
};
use crate::components::app::document_title::{room_badge, RoomBadge};
use crate::components::app::freenet_api::archived_recovery::look_again;
use crate::components::app::freenet_api::error_report::ErrorReport;
use crate::components::app::sync_info::{RoomSyncStatus, SYNC_INFO};
use crate::components::app::{MobileView, CREATE_ROOM_MODAL, CURRENT_ROOM, MOBILE_VIEW, ROOMS};
use crate::components::back_to_chat::BackToChatButton;
use crate::components::icons::{
    line_icon, IMPORT_ICON_PATH, JOIN_ICON_PATH, LOCK_ICON_PATH, PLUS_ICON_PATH, REORDER_ICON_PATH,
    SEARCH_ICON_PATH,
};
use crate::components::loading_dots::{SmallDots, WaveDots};
use crate::components::members::{ConnectionStatusIndicator, ImportIdentityModal};
use crate::components::mentions_inbox::MentionsInboxButton;
use crate::components::room_list::dm_rail_section::DmRailSection;
use crate::components::room_list::join_with_code_modal::JoinWithCodeModal;
use crate::components::tooltip::WithTooltip;
use crate::room_data::CurrentRoom;
use dioxus::logger::tracing::error;
use dioxus::prelude::*;
use dioxus_free_icons::{
    icons::fa_solid_icons::{FaChevronDown, FaChevronUp, FaTriangleExclamation},
    Icon,
};
use ed25519_dalek::VerifyingKey;
use river_core::room_state::privacy::PrivacyMode;

use crate::util::BUILD_TIMESTAMP_ISO;

// Stable Dioxus key for the reorder tail drop zone (keys must be unique and
// distinct from any room's `{room_key:?}`).
const TAIL_DROP_ZONE_KEY: &str = "room-reorder-tail-drop-zone";

// Stable Dioxus key for the single non-room state row (freenet/river#397). The
// three states are mutually exclusive, so they share one key and Dioxus reuses
// the element across transitions.
const ROOM_LIST_STATE_KEY: &str = "room-list-state";

// Stable Dioxus key for the "Restoring more rooms" note (freenet/river#802).
const RESTORING_MORE_KEY: &str = "room-list-restoring-more";
// Stable Dioxus key for the link to River's old address.
const FIRST_ADDRESS_KEY: &str = "room-list-first-address";

/// What the rooms rail shows in place of the room list (freenet/river#397).
/// When the `ROOMS` map is empty during startup / migration, a bare `<ul>`
/// rendered nothing, so a user with rooms still loading saw a blank list and
/// assumed data loss. This picks one of three explicit non-room states; a
/// non-empty list always wins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RoomListDisplay {
    /// Initial load hasn't resolved yet — wave dots + "Loading your rooms".
    Loading,
    /// A delegate/room migration is recovering rooms — wave dots + "Migrating…".
    Migrating,
    /// Load resolved and the user genuinely has no rooms — calm empty state.
    Empty,
    /// A load we KNOW involved rooms failed/stalled — error + Retry block, never
    /// a false "no rooms yet" (freenet/river#397 Codex review 4).
    LoadFailed,
    /// There is at least one room to render — show the list unchanged.
    List,
}

/// Pure decision for the rail's display state, split out so it is unit-testable
/// without the Dioxus runtime (freenet/river#397).
///
/// A non-empty room list ALWAYS renders the list — once there's something to
/// show, load/migration bookkeeping is irrelevant. Only when `room_count == 0`
/// do we disambiguate the non-room states: `Loading`/`Migrating` indicators, the
/// `LoadFailed` error+retry block, and the calm `Empty`. `Empty` is reached ONLY
/// from `Loaded`, so an unresolved / migrating / failed load never shows "no
/// rooms yet".
pub(crate) fn room_list_display_state(
    load_state: RoomsLoadState,
    room_count: usize,
) -> RoomListDisplay {
    if room_count > 0 {
        RoomListDisplay::List
    } else {
        match load_state {
            RoomsLoadState::Loading => RoomListDisplay::Loading,
            RoomsLoadState::Migrating => RoomListDisplay::Migrating,
            RoomsLoadState::Loaded => RoomListDisplay::Empty,
            RoomsLoadState::LoadFailed => RoomListDisplay::LoadFailed,
        }
    }
}

/// Whether the rail shows a "Restoring more rooms" note under a list that is
/// already showing (freenet/river#802). Once one room has loaded the rail
/// shows the list, so without it a partly restored list looked final while a
/// migration was still bringing rooms back. `walk_restoring` is the journaled
/// walk's answer ([`migration_journal::walk_may_restore_rooms`]). The sweep is
/// `Migrating` while a load worker is still running (`workers_pending`):
/// `Migrating` alone is not enough, because with rooms present a settling
/// worker leaves it until the load backstop fires (or for good, when it was
/// set after that), so a probe that set it and then found nothing would leave
/// the note up. With no rooms the full-size
/// `Migrating` state shows instead, so this is false there.
///
/// [`migration_journal::walk_may_restore_rooms`]:
///     crate::components::app::freenet_api::migration_journal::walk_may_restore_rooms
pub(crate) fn restoring_more_rooms(
    load_state: RoomsLoadState,
    workers_pending: bool,
    room_count: usize,
    walk_restoring: bool,
) -> bool {
    room_count > 0
        && ((load_state == RoomsLoadState::Migrating && workers_pending) || walk_restoring)
}

/// [`restoring_more_rooms`] read from the live state. Reads are fallible per
/// the signal-safety rules: anchored, and every failed read nudges, so a
/// contended read cannot leave the rail unsubscribed and the note stuck. An
/// unreadable signal shows no note this render (the nudge re-renders).
fn current_restoring_more_rooms() -> bool {
    use crate::components::app::chat_delegate::{pending_load_workers, LOAD_WORKERS_CHANGED};
    use crate::components::app::freenet_api::migration_journal;
    crate::util::signal_guard::anchor();
    // The journal session and the worker count are not signals; these
    // counters are, and are bumped when either changes.
    if migration_journal::JOURNAL_GATE_VERSION.try_read().is_err() {
        crate::util::signal_guard::schedule_nudge();
    }
    if LOAD_WORKERS_CHANGED.try_read().is_err() {
        crate::util::signal_guard::schedule_nudge();
    }
    let Ok(load_state) = ROOMS_LOAD_STATE.try_read().map(|g| *g) else {
        crate::util::signal_guard::schedule_nudge();
        return false;
    };
    let Ok(room_count) = ROOMS.try_read().map(|rooms| rooms.map.len()) else {
        crate::util::signal_guard::schedule_nudge();
        return false;
    };
    restoring_more_rooms(
        load_state,
        pending_load_workers() > 0,
        room_count,
        migration_journal::current_walk_may_restore_rooms(),
    )
}

/// Tooltip / accessible name for a room's unread badge.
///
/// The badge counts every unread message whatever the room's mode
/// (freenet/river#1254). In a
/// [`NotificationMode::MentionsAndReplies`](crate::room_data::NotificationMode)
/// room the label also says how many of them @mention the user or reply to
/// one of their messages, naming replies as well as mentions
/// (freenet/river#500). Singular-aware, so a count of 1 never reads
/// "1 unread messages".
pub(crate) fn unread_badge_label(badge: RoomBadge) -> String {
    let messages = match badge.count {
        1 => "1 unread message".to_string(),
        n => format!("{n} unread messages"),
    };
    match badge.mentions {
        Some(1) => format!("{messages}, 1 mention or reply"),
        Some(m) if m > 1 => format!("{messages}, {m} mentions or replies"),
        _ => messages,
    }
}

/// [`room_list_display_state`] read from the live signals.
///
/// Shared with the conversation panel's no-room screen (freenet/river#509).
/// That screen and this rail must never disagree about whether rooms are still
/// loading: below the 768px breakpoint the rail is `display:none` rather than
/// unmounted, and the default mobile view is Chat, so for the whole load window
/// the ONLY thing a phone user can see is the conversation panel. #397 put the
/// loading / migrating / failed states in the rail and nowhere else, which is
/// how "Create a new room, or get invited to an existing one" ended up being
/// what mobile shows a user whose rooms are still arriving — and, worse, what
/// it shows when the load has FAILED, hiding the Retry button behind advice to
/// create a room.
///
/// Reads are fallible per the Dioxus signal-safety rules. An unresolved
/// LOAD-STATE read falls back to `Loading`, never `Empty` — `Empty` is the one
/// state that tells the user there is nothing to wait for, so it must never be
/// something a failed read can produce.
///
/// The room-count read has no such guarantee, and deliberately: an unresolved
/// `ROOMS` read yields 0, so a successfully-read `Loaded` plus a failed count
/// does render `Empty`. That matches what the rail has always done (its
/// `room_items` memo returns an empty `Vec` on the same failure), and the
/// alternative — inventing a non-zero count — would render a list with nothing
/// in it. Both reads are one poll from correcting.
pub(crate) fn current_room_list_display() -> RoomListDisplay {
    let load_state = ROOMS_LOAD_STATE
        .try_read()
        .map(|g| *g)
        .unwrap_or(RoomsLoadState::Loading);
    let room_count = ROOMS.try_read().map(|rooms| rooms.map.len()).unwrap_or(0);
    room_list_display_state(load_state, room_count)
}

/// Convert UTC ISO timestamp to local time string
fn format_build_time_local() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        use js_sys::Date;
        let date = Date::new(&wasm_bindgen::JsValue::from_str(BUILD_TIMESTAMP_ISO));
        if date.to_string().as_string().is_some() {
            // Format as "YYYY-MM-DD HH:MM" in local time
            let year = date.get_full_year();
            let month = date.get_month() + 1; // JS months are 0-indexed
            let day = date.get_date();
            let hours = date.get_hours();
            let minutes = date.get_minutes();
            let offset_min = date.get_timezone_offset() as i32;
            let tz_str = if offset_min == 0 {
                "UTC".to_string()
            } else {
                // getTimezoneOffset returns minutes west of UTC, so negate
                let sign = if offset_min <= 0 { '+' } else { '-' };
                let abs = offset_min.unsigned_abs();
                format!("UTC{}{}", sign, abs / 60)
            };
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02} {}",
                year, month, day, hours, minutes, tz_str
            )
        } else {
            BUILD_TIMESTAMP_ISO.to_string()
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        BUILD_TIMESTAMP_ISO.to_string()
    }
}

#[component]
pub fn RoomList() -> Element {
    // Provided by `App`, so the user wait dots can tell these dialogs cover
    // the conversation and the Welcome screen (`user_wait_dots::LocalModals`).
    let local_modals = use_context::<crate::components::user_wait_dots::LocalModals>();
    let mut import_modal_active = local_modals.import_identity;
    let mut join_code_modal_active = local_modals.join_with_code;

    // Drag-and-drop reorder state (a local view preference). `dragged_room`
    // is the row currently being dragged; `drag_over_room` is the row the
    // cursor is hovering over, used to draw the insertion indicator;
    // `drag_over_end` is the same for the tail (move-to-end) drop zone.
    // All mutations to these are routed through `crate::util::defer()` per the
    // Dioxus signal-safety rules (this component reads them during render).
    let mut dragged_room = use_signal(|| None::<VerifyingKey>);
    let mut drag_over_room = use_signal(|| None::<VerifyingKey>);
    let mut drag_over_end = use_signal(|| false);

    // Touch-friendly reorder mode (freenet/river#348). HTML5 drag-and-drop is
    // pointer-only — browsers don't emit drag events for touch gestures — so a
    // toggle reveals per-row up/down controls that call the same input-agnostic
    // `move_room_up`/`move_room_down` persistence helpers. Read via `try_read`
    // and mutated through `crate::util::defer()` like the drag signals above.
    let mut reorder_mode = use_signal(|| false);

    // Memoize the room list to avoid reading signals during render.
    // Rooms render in the user's drag-chosen order first, then any
    // not-yet-positioned rooms in a deterministic order — see
    // `Rooms::ordered_room_keys` (raw `HashMap` order is unstable).
    let room_items = use_memo(move || {
        // CURRENT_ROOM is read (infallibly) BEFORE the fallible ROOMS read:
        // `try_read() -> Err` registers no subscription (dioxus-signal-safety
        // rules), so with the reads inverted an Err poll would leave this
        // memo with zero subscriptions — permanently frozen room list.
        //
        // That ordering alone is not enough (freenet/river#555): a contended pass
        // still drops the ROOMS subscription, leaving the list stuck until
        // CURRENT_ROOM happens to change. The anchor plus the deferred nudge make
        // it re-poll a macrotask later instead.
        crate::util::signal_guard::anchor();
        let current_room_key = CURRENT_ROOM.read().owner_key;
        // While a room opened from a link is shown, its own row is the
        // selected one; the room selected before it is not also highlighted.
        let current_room_key = match crate::public_room::VIEWED_ROOM.try_read() {
            Ok(viewed) if viewed.is_some() => None,
            Ok(_) => current_room_key,
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                current_room_key
            }
        };
        // While another mobile panel replaces the chat, Latest is hidden with
        // it, so the open room's row badges its unread messages too
        // (`.claude/rules/history-scrolling.md`).
        let chat_hidden = match MOBILE_VIEW.try_read() {
            Ok(view) => *view != MobileView::Chat,
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                false
            }
        };
        let Ok(rooms) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return Vec::new();
        };
        let mentions = match crate::mentions_log::MENTIONS_LOG.try_read() {
            Ok(log) => Some(log),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                None
            }
        };

        rooms
            .ordered_room_keys()
            .into_iter()
            .filter_map(|room_key| {
                let room_data = rooms.map.get(&room_key)?;
                // A room is "awaiting sync" only while it has placeholder state
                // AND has not been given up on. Once a placeholder room reaches
                // a terminal Error (the bounded contract-absent case,
                // freenet/river#290, or a failed GET/PUT send), show an error
                // marker with the stored error message in its tooltip.
                //
                // Scoped to placeholder-state rooms: a fully-synced room that
                // later hits some other transient `Error` should not show the
                // marker here.
                let sync_error: Option<ErrorReport> = if room_data.is_awaiting_initial_sync() {
                    // Second fallible read in this memo, so it nudges too: a
                    // contended pass drops the SYNC_INFO subscription and the
                    // room's error marker silently shows loading dots until an
                    // unrelated signal moves (freenet/river#555).
                    let status = match SYNC_INFO.try_read() {
                        Ok(si) => si.get_sync_status(&room_key).cloned(),
                        Err(_) => {
                            crate::util::signal_guard::schedule_nudge();
                            None
                        }
                    };
                    match status {
                        Some(RoomSyncStatus::Error(report)) => Some(report),
                        _ => None,
                    }
                } else {
                    None
                };
                let awaiting_sync = room_data.is_awaiting_initial_sync() && sync_error.is_none();
                let room_name = room_data.display_name();
                let is_current = current_room_key == Some(room_key);
                let is_private = room_data
                    .room_state
                    .configuration
                    .configuration
                    .privacy_mode
                    == PrivacyMode::Private;
                // Unread badge, surfaced in the rail so users who don't get
                // browser notifications (e.g. not on a localhost node) can
                // still see which rooms have new messages. It counts every
                // unread message whatever the mode (freenet/river#1254),
                // except that a Muted room counts 0 (no badge, ever,
                // freenet/river#500). The mode decides only whether the badge
                // is in the accent: a MentionsAndReplies room with no unread
                // mention or reply gets a quiet one.
                //
                // That mode's scan decrypts message bodies and is NOT cheap:
                // its unread tail is the whole message buffer whenever the
                // room has never been opened or the last-read marker aged
                // out. `room_badge` reads it through the per-room memo
                // `cached_mention_unread_count`, which is what keeps this memo
                // affordable on every ROOMS write; see that function's docs
                // before removing the memo.
                let mode = rooms.notification_mode(&room_key);
                // The open room's Latest button offers its unread messages
                // while the chat shows, so its row badges none.
                let badge = if is_current && !chat_hidden {
                    RoomBadge::default()
                } else {
                    room_badge(room_data, mode)
                };
                let unread = badge.count;
                // Unread mentions, marked beside an All room's count of every
                // unread message. A Mentions room's badge is loud for one
                // already, except for one the room was opened below: the read
                // marker is past it. A Muted room shows nothing.
                let marks_mentions = mode != crate::room_data::NotificationMode::Muted
                    && badge.mentions.unwrap_or(0) == 0;
                let mention_unread = match &mentions {
                    Some(log) if marks_mentions && (chat_hidden || !is_current) => {
                        log.unread_in(room_data)
                    }
                    _ => 0,
                };
                Some((
                    room_key,
                    room_name,
                    is_current,
                    awaiting_sync,
                    is_private,
                    unread,
                    badge,
                    mention_unread,
                    sync_error,
                ))
            })
            .collect::<Vec<_>>()
    });

    // Snapshot the drag-state signals once per render via `try_read` (fallible,
    // per the Dioxus signal-safety rules — a concurrent write borrow returns
    // Err here instead of panicking with "RefCell already borrowed" on
    // Firefox). Reused for the per-row highlight and the tail-zone visibility.
    let dragged_now: Option<VerifyingKey> = dragged_room.try_read().ok().and_then(|g| *g);
    let drag_over_now: Option<VerifyingKey> = drag_over_room.try_read().ok().and_then(|g| *g);
    let drag_over_end_now: bool = drag_over_end.try_read().map(|g| *g).unwrap_or(false);
    let reorder_now: bool = reorder_mode.try_read().map(|g| *g).unwrap_or(false);
    // Total rooms, used to disable the up control on the first row and the down
    // control on the last. Also gates the reorder toggle's visibility: with one
    // room there is nothing to reorder.
    let room_count: usize = room_items.read().len();

    // Rail display state (freenet/river#397): the list, loading or migration
    // progress, the failed block, or the calm empty state.
    //
    // Through the SHARED reader, which the conversation panel's no-room screen
    // also calls (freenet/river#509). Deriving it separately here is what let
    // the two surfaces disagree in the first place: #397 wired these states
    // into the rail and nowhere else, and below 768px the rail is
    // `display:none`, so mobile users saw none of them.
    let display = current_room_list_display();
    let restoring_more = current_restoring_more_rooms();
    let first_address_link = app_move::show_first_address_link();

    rsx! {
        aside {
            // Stable hook for the connection-indicator regression tests
            // (freenet/river#274): the rooms rail is the always-rendered
            // left column that carries the persistent connection pill, so
            // tests anchor on this testid instead of the brittle visible
            // text "Rooms".
            "data-testid": "rooms-rail",
            "aria-label": "Rooms",
            class: "w-full md:w-64 flex-shrink-0 bg-rail border-r border-border flex flex-col overflow-y-auto",
            // Mobile back button (hidden on desktop)
            div { class: "md:hidden flex items-center px-3 py-2 border-b border-border flex-shrink-0",
                BackToChatButton {
                    class: "p-2",
                    icon_size: 16,
                    testid: "rooms-back-to-chat-button",
                }
                // The brand, as the desktop rail shows it; the section
                // heading below already says "Rooms".
                div { "data-testid": "rail-brand-mobile", class: "ml-2 flex items-center gap-2.5",
                    img {
                        class: "w-[30px] h-[30px]",
                        src: asset!("/assets/river_logo.svg"),
                        alt: ""
                    }
                    span { class: "text-[18px] font-bold tracking-[-0.01em] text-text", "River" }
                }
                MentionsInboxButton { testid: "rail-mentions-button-mobile", class: "ml-auto" }
            }
            // Brand row (desktop): the dolphin and the wordmark.
            div {
                "data-testid": "rail-brand",
                class: "hidden md:flex items-center gap-2.5 h-[60px] px-[18px] flex-shrink-0",
                img {
                    class: "w-[30px] h-[30px]",
                    src: asset!("/assets/river_logo.svg"),
                    alt: ""
                }
                span { class: "text-[18px] font-bold tracking-[-0.01em] text-text", "River" }
                MentionsInboxButton { testid: "rail-mentions-button", class: "ml-auto" }
            }

            // Rooms header with create button
            div { class: "pl-[18px] pr-3 pt-3.5 pb-1.5 flex items-center justify-between",
                h2 { class: "text-xs font-semibold text-text-muted",
                    "Rooms"
                }
                div { class: "flex items-center gap-1",
                    // Reorder-mode toggle — the touch-friendly path to room
                    // reordering (freenet/river#348). Only meaningful with at
                    // least two rooms, so it's hidden below that to keep the
                    // header uncluttered on first load — but stays visible while
                    // reorder mode is on (even if rooms drop to one) so the user
                    // can always toggle back out rather than getting stuck.
                    if room_count > 1 || reorder_now {
                        button {
                            class: format!(
                                "p-1.5 rounded-md transition-colors {}",
                                if reorder_now {
                                    "text-link bg-accent-soft"
                                } else {
                                    "text-text-muted hover:text-text hover:bg-surface"
                                },
                            ),
                            title: if reorder_now { "Done reordering" } else { "Reorder rooms" },
                            "aria-label": "Reorder rooms",
                            "aria-pressed": "{reorder_now}",
                            "data-testid": "reorder-rooms-toggle",
                            onclick: move |_| {
                                // Defer the toggle per the Dioxus signal-safety
                                // rules — this component reads `reorder_mode`
                                // during render.
                                crate::util::defer(move || {
                                    let next = !*reorder_mode.peek();
                                    reorder_mode.set(next);
                                });
                            },
                            {line_icon(REORDER_ICON_PATH, 15)}
                        }
                    }
                    button {
                        r#type: "button",
                        "data-testid": "discover-rooms-button",
                        class: "flex items-center gap-1 px-2 min-h-10 rounded-md text-xs text-link hover:bg-surface transition-colors",
                        title: "Discover public rooms",
                        onclick: move |_| crate::components::discover::open_discover(),
                        {line_icon(SEARCH_ICON_PATH, 13)}
                        span { "Discover rooms" }
                    }
                    button {
                        r#type: "button",
                        "data-testid": "create-room-button",
                        class: "p-1 rounded-md text-text-muted hover:text-text hover:bg-surface transition-colors",
                        title: "Create Room",
                        "aria-label": "Create Room",
                        // Signal mutation from an event handler must be deferred
                        // (dioxus-signal-safety: direct writes here are the
                        // Firefox mobile RefCell re-entrancy crash path).
                        onclick: move |_| {
                            crate::util::defer(move || {
                                CREATE_ROOM_MODAL.write().show = true;
                            });
                        },
                        {line_icon(PLUS_ICON_PATH, 15)}
                    }
                }
            }

            // Announces the "Restoring more rooms" note to screen readers.
            // Always mounted, with only its text toggled: a live region
            // inserted together with its content is not reliably announced.
            div {
                class: "sr-only",
                role: "status",
                "aria-live": "polite",
                "data-testid": "room-list-restoring-status",
                if restoring_more { "Restoring more rooms" }
            }

            // Room list
            ul {
                "data-testid": "room-list",
                class: "flex-1 px-2.5 py-0.5 space-y-0.5",

                // Non-room states (freenet/river#397). Shown only when there are
                // no rooms to render — the room-item map and tail drop zone below
                // produce nothing while empty. Center the progress, failure or
                // empty-state hint in the rail.
                match display {
                    RoomListDisplay::Loading => rsx! {
                        li {
                            key: "{ROOM_LIST_STATE_KEY}",
                            "data-testid": "room-list-loading",
                            class: "flex flex-col items-center justify-center gap-2 py-10 px-4 text-center",
                            WaveDots { test_id: "room-list-loading-dots" }
                            span { class: "text-sm text-text-muted", "Loading your rooms" }
                        }
                    },
                    RoomListDisplay::Migrating => rsx! {
                        li {
                            key: "{ROOM_LIST_STATE_KEY}",
                            "data-testid": "room-list-migrating",
                            class: "flex flex-col items-center justify-center gap-2 py-10 px-4 text-center",
                            WaveDots { test_id: "room-list-migrating-dots" }
                            span { class: "text-sm text-text-muted", "Migrating your rooms" }
                            span { class: "text-xs text-text-muted opacity-70", "(one-time step after an update)" }
                        }
                    },
                    // A room opened from a link is listed below and is not a saved
                    // room, so "No rooms yet" would contradict it. The older-versions
                    // button has no other entry point, so it stays.
                    RoomListDisplay::Empty if crate::components::viewed_room::viewed_rail_row_shown() => rsx! {
                        li {
                            key: "{ROOM_LIST_STATE_KEY}",
                            class: "flex flex-col items-center justify-center py-2 px-4 text-center",
                            if first_address_link {
                                FirstAddressLink {}
                            }
                            if app_move::here() == app_move::Address::First {
                                button {
                                    r#type: "button",
                                    "data-testid": "room-list-empty-older-rooms",
                                    class: "px-3 py-1 rounded-lg text-xs text-text-muted hover:text-text transition-colors",
                                    onclick: move |_| look_again(),
                                    span { "Look for rooms from older versions" }
                                }
                            }
                        }
                    },
                    RoomListDisplay::Empty => rsx! {
                        li {
                            key: "{ROOM_LIST_STATE_KEY}",
                            "data-testid": "room-list-empty",
                            class: "flex flex-col items-center justify-center gap-1 py-10 px-4 text-center",
                            if first_address_link {
                                span { class: "text-sm text-text-muted", "Used River before?" }
                                span { class: "text-xs text-text-muted opacity-70", "River has a new address. If you had rooms at the old one, open it once to bring them here." }
                                FirstAddressLink {}
                            } else {
                                span { class: "text-sm text-text-muted", "No rooms yet" }
                            }
                            span { class: "text-xs text-text-muted opacity-70", "Create a room, find a public one with Discover rooms, or join with an invite code." }
                            button {
                                r#type: "button",
                                "data-testid": "room-list-empty-discover",
                                class: "mt-2 flex items-center justify-center gap-2 px-3 py-2 rounded-lg text-sm bg-accent text-white hover:opacity-90 transition-opacity",
                                onclick: move |_| crate::components::discover::open_discover(),
                                {line_icon(SEARCH_ICON_PATH, 14)}
                                span { "Discover rooms" }
                            }
                            // At the new address only the old one can look.
                            if app_move::here() == app_move::Address::First { button {
                                r#type: "button",
                                "data-testid": "room-list-empty-older-rooms",
                                class: "mt-1 px-3 py-1 rounded-lg text-xs text-text-muted hover:text-text transition-colors",
                                // Asks every older delegate version on this
                                // node, whatever an earlier look concluded.
                                onclick: move |_| look_again(),
                                span { "Look for rooms from older versions" }
                            } }
                        }
                    },
                    RoomListDisplay::LoadFailed => rsx! {
                        li {
                            key: "{ROOM_LIST_STATE_KEY}",
                            "data-testid": "room-list-error",
                            class: "flex flex-col items-center justify-center gap-3 py-10 px-4 text-center",
                            span { class: "text-sm text-text-muted", "Couldn't load your rooms" }
                            span { class: "text-xs text-text-muted opacity-70", "Check your connection and try again." }
                            button {
                                "data-testid": "room-list-retry-button",
                                class: "flex items-center justify-center gap-2 px-3 py-2 rounded-lg text-sm text-text-muted bg-surface hover:bg-surface-hover transition-colors",
                                // Retry re-fires the current-delegate load. Safe to
                                // call directly — `retry_rooms_load` defers its
                                // signal write and spawns via setTimeout(0) (Dioxus
                                // signal-safety rules).
                                onclick: move |_| retry_rooms_load(),
                                span { "Retry" }
                            }
                        }
                    },
                    RoomListDisplay::List => rsx! {},
                }

                // The room opened from a link: a row that is never saved.
                crate::components::viewed_room::ViewedRailRow {}

                {room_items.read().iter().enumerate().map(|(idx, (room_key, room_name, is_current, awaiting_sync, is_private, unread, badge, mention_unread, sync_error))| {
                    let room_key = *room_key;
                    let room_name = room_name.clone();
                    let is_current = *is_current;
                    let awaiting_sync = *awaiting_sync;
                    let is_private = *is_private;
                    let unread = *unread;
                    let badge = *badge;
                    let mention_unread = *mention_unread;
                    let mention_title = match mention_unread {
                        1 => "1 unread mention or reply".to_string(),
                        n => format!("{n} unread mentions or replies"),
                    };
                    let sync_error = sync_error.clone();
                    // Badge tooltip/accessible name: the unread messages, and
                    // in a mentions-mode room how many of them mention or
                    // reply to the user (see `unread_badge_label`).
                    let badge_title = unread_badge_label(badge);
                    let badge_aria = badge_title.clone();
                    // Row position, for disabling the up control on the first
                    // row and the down control on the last (reorder mode).
                    let is_first = idx == 0;
                    let is_last = idx + 1 == room_count;
                    // Drag feedback: dim the row being dragged, and draw a top
                    // border on the row the cursor is over (drop lands the
                    // dragged room immediately before it — see `move_room`).
                    // The 2px top border is always reserved (transparent →
                    // accent) so highlighting it on drag-over causes no layout
                    // shift.
                    let is_dragged = dragged_now == Some(room_key);
                    let is_drag_over = drag_over_now == Some(room_key);
                    let room_testid =
                        format!("room-item-{}", bs58::encode(room_key.to_bytes()).into_string());
                    rsx! {
                        li {
                            key: "{room_key:?}",
                            // Stable per-room hook for automation (freenet/river#25).
                            // Entity-ID pattern: `room-item-{base58(owner_vk)}`.
                            "data-testid": "{room_testid}",
                            // Rooms are reorderable by drag-and-drop. The whole
                            // row is the drag handle; the inner button still
                            // handles click-to-open (a click is distinct from a
                            // drag gesture).
                            draggable: "true",
                            class: format!(
                                "tooltip-frame rounded-lg cursor-grab active:cursor-grabbing select-none transition-opacity border-t-2 {} {}",
                                if is_dragged { "opacity-50" } else { "" },
                                if is_drag_over && !is_dragged { "border-accent" } else { "border-transparent" },
                            ),
                            ondragstart: move |_| {
                                // Defer every drag-state mutation per the
                                // signal-safety rules (this component reads
                                // these signals during render).
                                crate::util::defer(move || dragged_room.set(Some(room_key)));
                            },
                            ondragenter: move |_| {
                                // Fires on entering a new row (unlike ondragover,
                                // which fires continuously), so this won't churn
                                // re-renders on every mouse move.
                                crate::util::defer(move || {
                                    if *drag_over_room.peek() != Some(room_key) {
                                        drag_over_room.set(Some(room_key));
                                    }
                                });
                            },
                            ondragover: move |evt| {
                                // Required for the browser to treat this row as a
                                // valid drop target.
                                evt.prevent_default();
                            },
                            ondrop: move |evt| {
                                evt.prevent_default();
                                // Read the dragged key up front (peek: no
                                // subscription), then do all signal mutations
                                // and the persisted reorder inside one deferred,
                                // re-entrancy-safe closure.
                                let src = *dragged_room.peek();
                                crate::util::defer(move || {
                                    drag_over_room.set(None);
                                    dragged_room.set(None);
                                    if let Some(src) = src {
                                        if src != room_key {
                                            ROOMS.with_mut(|rooms| rooms.move_room(src, room_key));
                                            spawn(async move {
                                                if let Err(e) = save_rooms_to_delegate().await {
                                                    error!("Failed to save room order: {}", e);
                                                }
                                            });
                                        }
                                    }
                                });
                            },
                            ondragend: move |_| {
                                crate::util::defer(move || {
                                    dragged_room.set(None);
                                    drag_over_room.set(None);
                                    drag_over_end.set(false);
                                });
                            },
                            div { class: "flex items-center",
                            button {
                                r#type: "button",
                                "aria-current": if is_current { Some("page") } else { None },
                                class: format!(
                                    "flex-1 min-w-0 text-left px-2.5 h-[34px] rounded-lg text-[14.5px] transition-colors {}",
                                    // The open room is raised and semibold, not
                                    // blue: the accent is for counts and your name.
                                    if is_current {
                                        "bg-surface text-text font-semibold"
                                    } else if unread > 0 {
                                        "text-text font-semibold hover:bg-surface/60"
                                    } else {
                                        "text-text-secondary hover:text-text hover:bg-surface/60"
                                    }
                                ),
                                onclick: move |_| {
                                    // Defer signal mutations to a clean execution context to
                                    // prevent RefCell re-entrant borrow panics.
                                    crate::util::defer(move || {
                                        // The title effect applies the read rule
                                        // on this write.
                                        *CURRENT_ROOM.write() = CurrentRoom { owner_key: Some(room_key) };
                                        // Leave a public room being viewed read-only.
                                        crate::public_room::close();
                                        // Switch to chat view on mobile
                                        *MOBILE_VIEW.write() = MobileView::Chat;
                                        spawn(async move {
                                            if let Err(e) = save_rooms_to_delegate().await {
                                                error!("Failed to save current room selection: {}", e);
                                            }
                                        });
                                    });
                                },
                                div { class: "flex items-center gap-2",
                                    span { class: "block truncate flex-1", "{room_name}" }
                                    // Private-room lock — sits to the RIGHT of the
                                    // room name (after it in the flex row).
                                    if is_private {
                                        span {
                                            role: "img",
                                            class: "flex-shrink-0 text-text-muted",
                                            title: "Private room (members-only, end-to-end encrypted)",
                                            "aria-label": "Private room",
                                            {line_icon(LOCK_ICON_PATH, 14)}
                                        }
                                    }
                                    // Unread badge, absent for Muted rooms
                                    // (their count is always 0,
                                    // freenet/river#500) and for the open room
                                    // while the chat shows (see `room_items`).
                                    // The open room's badge is `md:hidden`: on
                                    // desktop the chat always shows, whatever
                                    // `MOBILE_VIEW` says.
                                    //
                                    // Styling mirrors the DM rail badge, plus
                                    // `flex-shrink-0` so a long truncated room
                                    // name can't squash it.
                                    if mention_unread > 0 {
                                        span {
                                            role: "img",
                                            class: if is_current {
                                                "flex-shrink-0 inline-flex md:hidden items-center justify-center w-[18px] h-[18px] rounded-full text-[11.5px] font-bold leading-none bg-[var(--color-link)] text-[var(--color-panel)]"
                                            } else {
                                                "flex-shrink-0 inline-flex items-center justify-center w-[18px] h-[18px] rounded-full text-[11.5px] font-bold leading-none bg-[var(--color-link)] text-[var(--color-panel)]"
                                            },
                                            "data-testid": "room-mention-badge",
                                            title: "{mention_title}",
                                            "aria-label": "{mention_title}",
                                            "@"
                                        }
                                    }
                                    if unread > 0 {
                                        span {
                                            role: "img",
                                            // In the accent when the room's mode
                                            // alerts for any of the messages, else
                                            // quiet: the count in the secondary text
                                            // colour inside a border-colour outline
                                            // (freenet/river#1254).
                                            class: format!(
                                                "ml-2 flex-shrink-0 {} items-center justify-center min-w-5 h-[18px] px-1.5 rounded-full text-[11.5px] font-bold tabular-nums {}",
                                                if is_current { "inline-flex md:hidden" } else { "inline-flex" },
                                                if badge.alerts() { "bg-accent-soft text-link" } else { "border border-border-hover text-text-secondary" },
                                            ),
                                            "data-alerts": if badge.alerts() { "true" } else { "false" },
                                            "data-testid": "room-unread-badge",
                                            title: "{badge_title}",
                                            "aria-label": "{badge_aria}",
                                            "{unread}"
                                        }
                                    }
                                    if awaiting_sync {
                                        SmallDots { test_id: "room-sync-dots" }
                                    } else if let Some(report) = sync_error {
                                        // Terminal sync failure for a placeholder room: the
                                        // bounded contract-absent case (freenet/river#290) or a
                                        // failed GET/PUT send. A warning marker instead of a
                                        // perpetual loading indicator; its tooltip explains, and it does
                                        // not copy (it sits inside the row's button, which
                                        // still opens the room, whose banner copies).
                                        WithTooltip {
                                            tip: report.summary.clone(),
                                            class: "flex-shrink-0 text-danger tooltip-host--end tooltip-host--framed tooltip-host--below",
                                            test_id: "room-sync-error-marker",
                                            role: "img",
                                            "aria-label": "Room sync failed: {report.label}",
                                            Icon { width: 12, height: 12, icon: FaTriangleExclamation }
                                        }
                                    }
                                }
                            }
                            // Touch-friendly reorder controls (freenet/river#348):
                            // up/down move the room one slot, calling the same
                            // input-agnostic persistence helpers the drag path
                            // uses. Disabled at the list boundaries (first row
                            // can't go up; last can't go down). Only rendered in
                            // reorder mode so the rail stays clean by default.
                            if reorder_now {
                                div { class: "flex items-center flex-shrink-0 pr-1 gap-0.5",
                                    button {
                                        r#type: "button",
                                        class: format!(
                                            "p-2 rounded-md transition-colors {}",
                                            if is_first {
                                                "text-text-muted/30 cursor-not-allowed"
                                            } else {
                                                "text-text-muted hover:text-accent hover:bg-surface"
                                            },
                                        ),
                                        disabled: is_first,
                                        title: "Move up",
                                        "aria-label": "Move room up",
                                        "data-testid": "reorder-room-up",
                                        onclick: move |evt| {
                                            // Sibling of the room-open button, so a tap
                                            // here must not bubble into row selection.
                                            evt.stop_propagation();
                                            // `move_room_up` is a no-op at the top, but
                                            // the button is also `disabled` there.
                                            crate::util::defer(move || {
                                                ROOMS.with_mut(|rooms| rooms.move_room_up(room_key));
                                                spawn(async move {
                                                    if let Err(e) = save_rooms_to_delegate().await {
                                                        error!("Failed to save room order: {}", e);
                                                    }
                                                });
                                            });
                                        },
                                        Icon { width: 14, height: 14, icon: FaChevronUp }
                                    }
                                    button {
                                        r#type: "button",
                                        class: format!(
                                            "p-2 rounded-md transition-colors {}",
                                            if is_last {
                                                "text-text-muted/30 cursor-not-allowed"
                                            } else {
                                                "text-text-muted hover:text-accent hover:bg-surface"
                                            },
                                        ),
                                        disabled: is_last,
                                        title: "Move down",
                                        "aria-label": "Move room down",
                                        "data-testid": "reorder-room-down",
                                        onclick: move |evt| {
                                            evt.stop_propagation();
                                            crate::util::defer(move || {
                                                ROOMS.with_mut(|rooms| rooms.move_room_down(room_key));
                                                spawn(async move {
                                                    if let Err(e) = save_rooms_to_delegate().await {
                                                        error!("Failed to save room order: {}", e);
                                                    }
                                                });
                                            });
                                        },
                                        Icon { width: 14, height: 14, icon: FaChevronDown }
                                    }
                                }
                            }
                            }
                        }
                    }
                }).collect::<Vec<_>>().into_iter()}

                // A migration is still bringing rooms back under a list that is
                // already showing (freenet/river#802).
                if restoring_more {
                    li {
                        key: "{RESTORING_MORE_KEY}",
                        "data-testid": "room-list-restoring-more",
                        class: "flex items-center gap-2 px-3 py-2 text-xs text-text-muted",
                        SmallDots { test_id: "room-list-restoring-dots" }
                        span { "Restoring more rooms" }
                    }
                }

                // Rooms beside these may still be at River's old address.
                if first_address_link && display == RoomListDisplay::List {
                    li {
                        key: "{FIRST_ADDRESS_KEY}",
                        class: "flex px-1 py-1",
                        FirstAddressLink {}
                    }
                }

                // Tail drop zone: only present mid-drag. Every row drop inserts
                // the dragged room BEFORE its target, so the final slot would be
                // unreachable without a dedicated end target. Shown only while a
                // drag is in progress so it never adds layout when idle.
                if dragged_now.is_some() {
                    li {
                        key: "{TAIL_DROP_ZONE_KEY}",
                        class: format!(
                            "h-8 rounded-lg border-2 border-dashed transition-colors flex items-center justify-center text-xs text-text-muted {}",
                            if drag_over_end_now { "border-accent bg-accent/10" } else { "border-border/40" },
                        ),
                        "aria-label": "Move to end",
                        ondragenter: move |_| {
                            crate::util::defer(move || {
                                if !*drag_over_end.peek() {
                                    drag_over_end.set(true);
                                }
                            });
                        },
                        ondragover: move |evt| {
                            evt.prevent_default();
                        },
                        ondragleave: move |_| {
                            crate::util::defer(move || drag_over_end.set(false));
                        },
                        ondrop: move |evt| {
                            evt.prevent_default();
                            let src = *dragged_room.peek();
                            crate::util::defer(move || {
                                drag_over_end.set(false);
                                drag_over_room.set(None);
                                dragged_room.set(None);
                                if let Some(src) = src {
                                    ROOMS.with_mut(|rooms| rooms.move_room_to_end(src));
                                    spawn(async move {
                                        if let Err(e) = save_rooms_to_delegate().await {
                                            error!("Failed to save room order: {}", e);
                                        }
                                    });
                                }
                            });
                        },
                        "Drop here to move to end"
                    }
                }
            }

            // Direct Messages section under the room list — surfaces DM
            // threads across ALL rooms so a user with DMs in Room B can
            // see them while focused on Room A (zorolin's feedback,
            // 2026-05-16). Hidden when empty so it doesn't clutter the
            // first-load experience.
            DmRailSection {}

            crate::components::older_rooms::OlderRooms { offer_button: room_count > 0 }

            // Bottom actions: visible, quiet and outlined, since they are how
            // a newcomer joins a room or restores an identity.
            div { class: "px-3 pt-2.5 pb-2.5 space-y-1.5 flex-shrink-0",
                // Enter a portable invite code (freenet/river#381). Lets a user
                // join a room from a bare code — no host-baked link needed —
                // which is the only practical path on hosts like try.freenet.org.
                button {
                    "data-testid": "join-with-code-button",
                    class: "{RAIL_ACTION_CLASS}",
                    // Deferred: the wait-dot hosts read this handle too.
                    onclick: move |_| {
                        crate::util::defer(move || {
                            if let Ok(mut v) = join_code_modal_active.try_write() {
                                *v = true;
                            }
                        })
                    },
                    {line_icon(JOIN_ICON_PATH, 15)}
                    span { "Enter invite code" }
                }
                button {
                    "data-testid": "import-id-button",
                    class: "{RAIL_ACTION_CLASS}",
                    onclick: move |_| {
                        crate::util::defer(move || {
                            if let Ok(mut v) = import_modal_active.try_write() {
                                *v = true;
                            }
                        })
                    },
                    {line_icon(IMPORT_ICON_PATH, 15)}
                    span { "Import ID" }
                }
            }

            // WebSocket connection status pill — kept in the always-rendered
            // left rail so it stays visible for users with no rooms yet
            // (Bug #5, Ivvor on Matrix 2026-05-17). Previously lived in the
            // right-hand member panel, which is hidden when no room is
            // selected.
            // Footer: the connection state and the build.
            div { "data-testid": "rail-footer", class: "border-t border-border pt-2.5 pb-3 flex-shrink-0",
                ConnectionStatusIndicator {}
                // Build info (local time)
                div { class: "px-4 pt-1 text-[11.5px] text-text-muted",
                    {"Built: "} {format_build_time_local()}
                }
            }
        }
        ImportIdentityModal {
            is_active: import_modal_active
        }
        JoinWithCodeModal {
            is_active: join_code_modal_active
        }
    }
}

/// The rail's bottom actions: quiet outlined buttons, not filled ones.
const RAIL_ACTION_CLASS: &str = "w-full flex items-center gap-2 h-[34px] px-2.5 rounded-lg border border-border-hover text-[13.5px] font-medium text-text-secondary hover:text-text hover:bg-surface transition-colors";

#[cfg(test)]
mod tests {
    use super::*;

    /// The badge copy must say what the number counts: every unread message
    /// (freenet/river#1254), plus, in a mentions-mode room, the @mentions AND
    /// replies among them, since naming only mentions understates it
    /// (freenet/river#500). Never "1 unread messages".
    #[test]
    fn unread_badge_label_names_what_it_counts() {
        let all = |count| RoomBadge {
            count,
            mentions: None,
        };
        let mentions = |count, m| RoomBadge {
            count,
            mentions: Some(m),
        };
        assert_eq!(unread_badge_label(all(1)), "1 unread message");
        assert_eq!(unread_badge_label(all(4)), "4 unread messages");
        // freenet/river#1254: a mentions-only room counts every message too,
        // and names the mentions and replies among them.
        assert_eq!(unread_badge_label(mentions(4, 0)), "4 unread messages");
        assert_eq!(
            unread_badge_label(mentions(1, 1)),
            "1 unread message, 1 mention or reply"
        );
        assert_eq!(
            unread_badge_label(mentions(5, 3)),
            "5 unread messages, 3 mentions or replies"
        );
    }

    /// freenet/river#397: the initial load hasn't resolved and there are no
    /// rooms yet → show the loading indicator, NOT a blank list or a premature
    /// "no rooms yet".
    #[test]
    fn loading_with_no_rooms_shows_loading() {
        assert_eq!(
            room_list_display_state(RoomsLoadState::Loading, 0),
            RoomListDisplay::Loading
        );
    }

    /// freenet/river#397: a migration is in progress with the map still empty
    /// (Ivvor's case) → show "Migrating…", never "no rooms yet".
    #[test]
    fn migrating_with_no_rooms_shows_migrating() {
        assert_eq!(
            room_list_display_state(RoomsLoadState::Migrating, 0),
            RoomListDisplay::Migrating
        );
    }

    /// freenet/river#397: the load resolved and the user genuinely has no rooms
    /// → the calm empty state (only reachable from `Loaded`).
    #[test]
    fn loaded_with_no_rooms_shows_empty() {
        assert_eq!(
            room_list_display_state(RoomsLoadState::Loaded, 0),
            RoomListDisplay::Empty
        );
    }

    /// freenet/river#397 Codex review 4: a failed load with no rooms → the
    /// LoadFailed error+retry block, NOT a false "no rooms yet".
    #[test]
    fn load_failed_with_no_rooms_shows_error() {
        assert_eq!(
            room_list_display_state(RoomsLoadState::LoadFailed, 0),
            RoomListDisplay::LoadFailed
        );
    }

    /// freenet/river#397: any rooms present → render the list, regardless of the
    /// load state (mid-migration, still-loading, resolved, OR failed). Once
    /// there's something to show, load bookkeeping is irrelevant — a partial load
    /// that fetched SOME rooms shows them rather than the error block.
    #[test]
    fn any_rooms_shows_list_regardless_of_load_state() {
        for state in [
            RoomsLoadState::Loading,
            RoomsLoadState::Migrating,
            RoomsLoadState::Loaded,
            RoomsLoadState::LoadFailed,
        ] {
            assert_eq!(
                room_list_display_state(state, 1),
                RoomListDisplay::List,
                "{state:?} with rooms must render the list"
            );
            assert_eq!(
                room_list_display_state(state, 7),
                RoomListDisplay::List,
                "{state:?} with rooms must render the list"
            );
        }
    }

    /// freenet/river#802: a list that is showing while a migration still
    /// restores rooms carries a "Restoring more rooms" note; a settled list,
    /// or an empty one (which shows the full Migrating state), does not.
    #[test]
    fn restoring_more_rooms_only_under_a_list_while_restoring() {
        // The sweep: Migrating while a load worker runs.
        assert!(restoring_more_rooms(
            RoomsLoadState::Migrating,
            true,
            1,
            false
        ));
        // A stale Migrating (every worker settled) shows nothing: with rooms
        // present nothing resolves it, and the note must not stick.
        assert!(!restoring_more_rooms(
            RoomsLoadState::Migrating,
            false,
            1,
            false
        ));
        // The walk, whatever the load state.
        assert!(restoring_more_rooms(RoomsLoadState::Loaded, false, 3, true));
        assert!(restoring_more_rooms(
            RoomsLoadState::Loading,
            false,
            3,
            true
        ));
        for state in [
            RoomsLoadState::Loading,
            RoomsLoadState::Loaded,
            RoomsLoadState::LoadFailed,
        ] {
            for workers in [false, true] {
                assert!(
                    !restoring_more_rooms(state, workers, 3, false),
                    "{state:?} workers={workers}"
                );
            }
        }
        // No rooms: the full-size Migrating state shows instead.
        assert!(!restoring_more_rooms(
            RoomsLoadState::Migrating,
            true,
            0,
            true
        ));
    }

    /// freenet/river#397 (#1 safety invariant): a genuinely-new user, once the
    /// load resolves (`Loaded`) with zero rooms, lands on the calm empty state —
    /// never perpetual loading dots. (The resolution itself — Loading→Loaded via the
    /// completion signal / backstop — is pinned by the chat_delegate tests.)
    #[test]
    fn new_user_resolves_to_empty_not_stuck_loading() {
        assert_eq!(
            room_list_display_state(RoomsLoadState::Loaded, 0),
            RoomListDisplay::Empty,
            "a resolved new user with no rooms must show Empty, never Loading"
        );
    }
}
