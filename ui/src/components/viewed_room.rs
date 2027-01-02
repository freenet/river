//! The read-only pane for a room opened by `?room=` link (freenet/river#513).
//! State and rules: [`crate::public_room`].

use crate::components::app::chat_delegate::{RoomsLoadState, ROOMS_LOAD_STATE};
use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
use crate::components::app::{MobileView, MOBILE_VIEW, ROOMS, SYNC_STATUS};
use crate::components::back_to_chat::BackToChatButton;
use crate::components::conversation::avatar;
use crate::components::icons::{
    line_icon, CHEVRON_DOWN_ICON_PATH, CHEVRON_UP_ICON_PATH, MENU_ICON_PATH,
};
use crate::public_join::{self, offers_join, JoinPhase, JOIN};
use crate::public_room::{
    close, composer_note, fetch_action, request_fetch, resume, retry, retry_handle, waiting_hint,
    FetchAction, ViewedRoom, ViewedRoomStatus, VIEWED_ROOM,
};
use crate::short_handle::ShortHandle;
use crate::short_resolve;
use crate::util::display_name::{contains_hidden_chars, display_nickname, EMOJI_REJECTION_MESSAGE};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::configuration::Configuration;
use river_core::room_state::member::MemberId;
use river_core::room_state::ChatRoomStateV1;
use std::collections::HashMap;
use std::time::UNIX_EPOCH;

/// What every way of leaving a room you have not joined says.
const CLOSE_LABEL: &str = "Close this room (you haven't joined)";

/// Whether a load state is final for the viewer: anything but still loading
/// or migrating. A failed load is final too, so a visitor can still view a room
/// (the user's own rooms are not known then, but nothing more will arrive).
pub(crate) fn load_settled(state: RoomsLoadState) -> bool {
    !matches!(state, RoomsLoadState::Loading | RoomsLoadState::Migrating)
}

/// Whether the user's rooms have finished loading. A contended signal counts as
/// NOT settled: an answer is held rather than risk claiming the user's own room
/// as a visitor's, and the pane's effect nudges and re-runs to release it.
pub(crate) fn rooms_loaded() -> bool {
    ROOMS_LOAD_STATE
        .try_read()
        .map(|s| load_settled(*s))
        .unwrap_or(false)
}

/// Notices the socket coming up, and keeps that until the pane has acted on it:
/// a pass that stops early at a busy signal leaves it for the re-run.
#[derive(Default)]
struct ConnectEdge {
    connected: std::cell::Cell<bool>,
    owed: std::cell::Cell<bool>,
}

impl ConnectEdge {
    /// Record the socket's state. `true` when it has just come up.
    fn note(&self, connected: bool) -> bool {
        let came_up = connected && !self.connected.replace(connected);
        self.connected.set(connected);
        self.owed.set(connected && (came_up || self.owed.get()));
        came_up
    }

    /// Whether a connect is still to be acted on; it no longer is afterwards.
    fn take(&self) -> bool {
        self.owed.replace(false)
    }
}

#[component]
pub fn ViewedRoomPane() -> Element {
    // Fetch once connected; the answer subscribes once the room is known to be
    // public. After each reconnect, fetch and subscribe again.
    let connects = use_hook(|| std::rc::Rc::new(ConnectEdge::default()));
    let asked = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(false)));
    // The short link whose resolver GET this pane has sent.
    let resolve_asked: std::rc::Rc<std::cell::Cell<Option<ShortHandle>>> =
        use_hook(|| std::rc::Rc::new(std::cell::Cell::new(None)));
    use_effect(move || {
        crate::util::signal_guard::anchor();
        let connected = match SYNC_STATUS.try_read() {
            Ok(s) => matches!(&*s, SynchronizerStatus::Connected),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
        };
        // Only the lookup's first connect: a reconnect is not part of its timing.
        if connects.note(connected) && !asked.get() {
            crate::public_room::lookup_log("ws open");
        }
        if connected {
            // Route an answer held while the user's rooms loaded; the redirect
            // below opens it as theirs when it is.
            match ROOMS_LOAD_STATE.try_read() {
                Ok(state) => {
                    if load_settled(*state) {
                        crate::public_room::release_held();
                    }
                }
                // Stay subscribed: re-run once the signal is readable.
                Err(_) => crate::util::signal_guard::schedule_nudge(),
            }
        }
        let Ok(viewed) = VIEWED_ROOM.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return;
        };
        // A short link: resolve the handle first, in parallel with nothing
        // else (not gated on the user's rooms loading). The no-sync example
        // build has no socket and is answered from fixtures.
        if let Some(ViewedRoom {
            owner_vk: None,
            handle: Some(handle),
            status,
        }) = viewed.as_ref()
        {
            let can_send = connected || cfg!(feature = "no-sync");
            if short_resolve::should_request(can_send, resolve_asked.get(), *handle, status) {
                resolve_asked.set(Some(*handle));
                short_resolve::request(*handle);
            }
            return;
        }
        // Not (or no longer) a short link being resolved: a later link to the
        // same handle, followed in place, must send its own GET.
        resolve_asked.set(None);
        let Some(ViewedRoom {
            owner_vk: Some(owner_vk),
            status,
            ..
        }) = viewed.as_ref()
        else {
            return;
        };
        let owner_vk = *owner_vk;
        let ours = match ROOMS.try_read() {
            Ok(rooms) => rooms.map.contains_key(&owner_vk),
            // Not known yet: decided by the re-run, which still sees the connect.
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
        };
        match fetch_action(connected, connects.take(), asked.get(), ours, status) {
            Some(FetchAction::Get) => {
                asked.set(true);
                request_fetch(owner_vk);
            }
            Some(FetchAction::Resume) => resume(owner_vk),
            None => {}
        }
    });

    // A room the user already belongs to opens as their own room, not as a
    // visitor's view of it. ROOMS may hydrate after the link was read.
    use_effect(move || {
        crate::util::signal_guard::anchor();
        let owner = match VIEWED_ROOM.try_read() {
            Ok(v) => v.as_ref().and_then(|r| r.owner_vk),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
        };
        let Some(owner) = owner else { return };
        let Ok(rooms) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return;
        };
        if rooms.map.contains_key(&owner) {
            // The timer can fire long after the effect ran (a loaded WebKit
            // delays it by 150 ms or more): the viewer may show another room
            // by then (freenet/river#1047). It re-checks inside.
            crate::public_room::redirect_to_member_room(owner);
        }
    });

    let viewed = match VIEWED_ROOM.try_read() {
        Ok(v) => v.clone(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! { div { class: "flex-1" } };
        }
    };
    let Some(viewed) = viewed else {
        return rsx! { div { class: "flex-1" } };
    };
    let from_discover = crate::components::discover::opened_from_discover(viewed.owner_vk);

    rsx! {
        div {
            class: "flex-1 flex flex-col min-w-0 bg-bg",
            "data-testid": "viewed-room",
            if from_discover {
                crate::components::discover::BackToDiscover {}
            }
            match viewed.status {
                ViewedRoomStatus::Public(state) => rsx! {
                    PublicRoomView { owner_vk: viewed.owner_vk, state: *state }
                },
                other => rsx! {
                    Notice { status: other, owner_vk: viewed.owner_vk, handle: viewed.handle }
                },
            }
        }
    }
}

fn close_button() -> Element {
    rsx! {
        button {
            r#type: "button",
            "data-testid": "viewed-room-close",
            class: "flex-shrink-0 px-3 py-2 bg-surface hover:bg-surface-hover border border-border rounded-lg text-text-muted hover:text-text text-sm transition-colors",
            title: CLOSE_LABEL,
            "aria-label": CLOSE_LABEL,
            onclick: move |_| close(),
            "Close"
        }
    }
}

#[component]
fn Notice(
    status: ViewedRoomStatus,
    owner_vk: Option<ed25519_dalek::VerifyingKey>,
    handle: Option<ShortHandle>,
) -> Element {
    let (testid, title, body) = match &status {
        ViewedRoomStatus::Resolving => {
            let connected = SYNC_STATUS
                .try_read()
                .map(|s| matches!(&*s, SynchronizerStatus::Connected))
                .unwrap_or(false);
            (
                "viewed-room-resolving",
                "Opening short link".to_string(),
                short_resolve::waiting_hint(connected || cfg!(feature = "no-sync")).to_string(),
            )
        }
        ViewedRoomStatus::HandleNotFound => (
            "viewed-room-handle-not-found",
            "Short link not found".to_string(),
            "This short link isn't registered yet.".to_string(),
        ),
        ViewedRoomStatus::HandleTransportError => (
            "viewed-room-handle-error",
            "Couldn't look up this short link".to_string(),
            "The lookup failed before it got an answer, which says nothing about the link. Check your connection and try again."
                .to_string(),
        ),
        ViewedRoomStatus::HandleTimedOut => (
            "viewed-room-handle-timed-out",
            "No answer yet".to_string(),
            "Nothing replied about this short link. Check your connection and try again."
                .to_string(),
        ),
        ViewedRoomStatus::Loading => {
            // Before the GET is sent the pane is waiting on the connection.
            // An unreadable signal falls back to the usual text.
            let connected = SYNC_STATUS
                .try_read()
                .map(|s| matches!(&*s, SynchronizerStatus::Connected));
            let held = crate::public_room::ANSWER_HELD.try_read().map(|v| *v);
            let hint = match (connected, held) {
                (Ok(c), Ok(h)) => waiting_hint(c, h),
                _ => None,
            };
            (
                "viewed-room-loading",
                "Looking for this room".to_string(),
                hint.unwrap_or("Asking the network for the room. This can take a few seconds.")
                    .to_string(),
            )
        }
        ViewedRoomStatus::NotFound => (
            "viewed-room-not-found",
            "Room not found".to_string(),
            "No peer has this room right now, or it could not be read.".to_string(),
        ),
        ViewedRoomStatus::InviteOnly => (
            "viewed-room-invite-only",
            "This room is invite-only".to_string(),
            "Its messages and members are private. To join, ask a member for an invitation."
                .to_string(),
        ),
        ViewedRoomStatus::TimedOut => (
            "viewed-room-timed-out",
            "No answer yet".to_string(),
            "Nothing replied about this room. Check your connection and try again.".to_string(),
        ),
        ViewedRoomStatus::Invalid(e) => (
            "viewed-room-invalid",
            "Invalid room link".to_string(),
            e.message(),
        ),
        ViewedRoomStatus::Public(_) => ("viewed-room-loading", String::new(), String::new()),
    };
    let can_retry = (matches!(
        status,
        ViewedRoomStatus::NotFound | ViewedRoomStatus::TimedOut
    ) && owner_vk.is_some())
        || (matches!(
            status,
            ViewedRoomStatus::HandleNotFound
                | ViewedRoomStatus::HandleTransportError
                | ViewedRoomStatus::HandleTimedOut
        ) && handle.is_some());
    rsx! {
        div { class: "flex-1 flex items-center justify-center p-6",
            div {
                class: "max-w-md text-center",
                "data-testid": "{testid}",
                h2 { class: "text-lg font-semibold text-text mb-2", "{title}" }
                p { class: "text-sm text-text-muted mb-4", "{body}" }
                div { class: "flex justify-center gap-2",
                    if can_retry {
                        button {
                            r#type: "button",
                            "data-testid": "viewed-room-retry",
                            class: "px-3 py-2 bg-surface hover:bg-surface-hover border border-border rounded-lg text-text text-sm transition-colors",
                            onclick: move |_| {
                                if let Some(owner_vk) = owner_vk {
                                    crate::util::defer(move || retry(owner_vk));
                                } else if let Some(handle) = handle {
                                    crate::util::defer(move || retry_handle(handle));
                                }
                            },
                            "Try again"
                        }
                    }
                    {close_button()}
                }
            }
        }
    }
}

/// One line of the history.
struct Line {
    /// Who wrote it, when, and how long: tells one message from another when
    /// the window is full and an arrival replaces the oldest.
    id: String,
    author: String,
    /// The author's member-ID tag when their name collides (freenet/river#1213).
    author_tag: Option<String>,
    /// The author's avatar hue for this viewer, as a member of the room would
    /// see it (freenet/river#1251). `None` leaves the disc neutral.
    hue: Option<u16>,
    when: String,
    html: String,
}

/// This viewer's avatar hue for each member `state` lists, the same value a
/// member of the room sees for them: [`avatar::display_hue`] under this
/// viewer's salt for the room, keyed on the member's verifying key
/// (freenet/river#1251). The salt is the one the joined view uses
/// (`avatar_salt.rs`), so a room looks the same before and after joining. With
/// no owner or no salt (the seed not read yet) there is no hue and the discs
/// stay neutral; the salt arriving renders again.
fn viewed_hues<'a>(
    state: &'a ChatRoomStateV1,
    owner_vk: Option<&VerifyingKey>,
) -> impl Fn(MemberId) -> Option<u16> + 'a {
    let ctx = owner_vk.and_then(|owner| {
        crate::avatar_salt::ensure_avatar_salt(owner.to_bytes());
        // A contended read anchors and nudges, so the nudge renders this
        // again (#555).
        crate::avatar_salt::salt_for_render(&owner.to_bytes()).map(|salt| (*owner, salt))
    });
    move |member| {
        let (owner, salt) = ctx.as_ref()?;
        let vk = avatar::member_vk_bytes(state, owner, member)?;
        Some(avatar::display_hue(salt, &vk))
    }
}

/// The member-ID tags for a viewed room's colliding names (freenet/river#1213),
/// as a member of the room would see them. None before the owner is known.
fn viewed_name_tags(
    state: &ChatRoomStateV1,
    owner_vk: Option<&VerifyingKey>,
) -> std::rc::Rc<crate::util::name_collision::NameTags<MemberId>> {
    owner_vk
        .map(|owner| crate::util::name_collision::name_tags_for_room(state, owner, &HashMap::new()))
        .unwrap_or_default()
}

/// The shown messages, oldest first: public text only, as the room's actions
/// (edits, deletions) leave it. Nicknames pass through the same sanitiser the
/// member's own view uses.
fn lines(
    state: &ChatRoomStateV1,
    tags: &crate::util::name_collision::NameTags<MemberId>,
    hue_of: &dyn Fn(MemberId) -> Option<u16>,
) -> Vec<Line> {
    let no_secrets = HashMap::new();
    state
        .recent_messages
        .display_messages()
        .filter_map(|m| {
            let text = state.recent_messages.effective_text(m)?;
            let author = state
                .member_info
                .canonical(m.message.author)
                .map(|i| display_nickname(&i.member_info.preferred_nickname, &no_secrets))
                .unwrap_or_else(|| short_id(m.message.author));
            let ms = m
                .message
                .time
                .duration_since(UNIX_EPOCH.into())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            Some(Line {
                id: format!("{:?}:{ms}:{}", m.message.author, text.len()),
                author,
                author_tag: tags.get(m.message.author).map(str::to_owned),
                hue: hue_of(m.message.author),
                when: crate::util::format_utc_as_full_datetime(ms),
                html: crate::components::conversation::message_to_html(&text),
            })
        })
        .collect()
}

fn short_id(id: MemberId) -> String {
    let s = format!("{id:?}");
    s.chars().take(8).collect()
}

/// The people in the room as its member list shows them: the owner first, then
/// the members, by nickname. Provisional (message-only) authors are not listed,
/// as in a joined room's list.
///
/// Each name comes with its member-ID tag when it collides (freenet/river#1213).
fn member_names(
    state: &ChatRoomStateV1,
    owner_vk: Option<&VerifyingKey>,
) -> Vec<(String, Option<String>, Option<u16>)> {
    let no_secrets = HashMap::new();
    let tags = viewed_name_tags(state, owner_vk);
    let hue_of = viewed_hues(state, owner_vk);
    let name_of = |id: MemberId| {
        let name = state
            .member_info
            .canonical(id)
            .map(|mi| display_nickname(&mi.member_info.preferred_nickname, &no_secrets))
            .unwrap_or_else(|| crate::util::display_name::UNKNOWN_MEMBER.to_string());
        (name, tags.get(id).map(str::to_owned), hue_of(id))
    };
    let mut names = Vec::new();
    if let Some(owner) = owner_vk {
        names.push(name_of(MemberId::from(*owner)));
    }
    let mut rest: Vec<(String, Option<String>, Option<u16>)> = state
        .members
        .members
        .iter()
        .map(|m| name_of(m.member.id()))
        .collect();
    rest.sort_by_key(|(n, _, _)| n.to_lowercase());
    names.extend(rest);
    names
}

/// The label of the member count in the header and the list.
pub(crate) fn member_count_label(count: usize) -> String {
    if count == 1 {
        "1 member".to_string()
    } else {
        format!("{count} members")
    }
}

/// The members panel for a viewed room: names only, read from the viewed
/// room's state. A visitor is listed once their first message has landed.
#[component]
pub fn ViewedMemberList() -> Element {
    crate::util::signal_guard::anchor();
    let viewed = match VIEWED_ROOM.try_read() {
        Ok(v) => v.clone(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! {};
        }
    };
    let Some(ViewedRoom {
        owner_vk,
        status: ViewedRoomStatus::Public(state),
        ..
    }) = viewed
    else {
        return rsx! {};
    };
    let names = member_names(&state, owner_vk.as_ref());
    let total = names.len();
    rsx! {
        aside {
            "data-testid": "members-rail",
            "aria-label": "Members",
            id: "members-rail",
            class: "w-full md:w-62 flex-shrink-0 bg-rail border-l border-border flex flex-col",
            div { class: "pl-4 pr-2.5 py-3 border-b border-border flex-shrink-0",
                div { class: "flex items-center gap-2 min-h-9",
                    BackToChatButton {
                        class: "md:hidden p-1",
                        icon_size: 14,
                        testid: "members-back-to-chat-button",
                        current_room_badge: "members-current-room-unread-badge",
                    }
                    h2 { class: "flex-1 min-w-0 text-[14.5px] font-bold text-text flex items-center gap-2",
                        span { class: "truncate", "Members" }
                        span { class: "text-xs font-medium text-text-muted tabular-nums", "{total}" }
                    }
                }
            }
            ul {
                "data-testid": "member-list",
                class: "flex-1 px-2 py-2 space-y-0.5 overflow-y-auto min-h-0",
                for (i, (name, tag, hue)) in names.into_iter().enumerate() {
                    li {
                        key: "{i}",
                        "data-testid": "viewed-room-member",
                        class: "h-10 px-2 gap-2.5 rounded-lg text-[14px] text-text-secondary flex items-center min-w-0",
                        span {
                            "aria-hidden": "true",
                            class: if hue.is_some() { "msg-avatar member-avatar msg-avatar-hued" } else { "msg-avatar member-avatar" },
                            style: avatar::avatar_style(hue),
                            "{avatar::initials(&name)}"
                        }
                        span { class: "truncate min-w-0", "{name}" }
                        if let Some(tag) = tag.as_deref() {
                            span { class: "flex-shrink-0", {crate::components::members::member_id_tag("viewed-room-member-id-tag", &name, tag)} }
                        }
                    }
                }
            }
        }
    }
}

/// The room state [`ViewedRailRow`] shows a row for, if any. The one place
/// that decides whether the rail has a viewed row, so the row and
/// [`viewed_rail_row_shown`] cannot disagree.
fn rail_row_state(viewed: &Option<ViewedRoom>) -> Option<&ChatRoomStateV1> {
    match viewed {
        Some(ViewedRoom {
            owner_vk: Some(_),
            status: ViewedRoomStatus::Public(state),
            ..
        }) => Some(state),
        _ => None,
    }
}

/// Whether [`ViewedRailRow`] is showing a row. The rail's "No rooms yet" panel
/// counts saved rooms only, so it checks this to avoid contradicting a viewed
/// room listed right below it. An unreadable signal reads as `false`.
pub(crate) fn viewed_rail_row_shown() -> bool {
    crate::util::signal_guard::anchor();
    match VIEWED_ROOM.try_read() {
        Ok(v) => rail_row_state(&v).is_some(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            false
        }
    }
}

/// The viewed room's row in the room rail: shown while the room is open, never
/// saved. The x closes it.
#[component]
pub fn ViewedRailRow() -> Element {
    crate::util::signal_guard::anchor();
    let viewed = match VIEWED_ROOM.try_read() {
        Ok(v) => v.clone(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            return rsx! {};
        }
    };
    let Some(state) = rail_row_state(&viewed) else {
        return rsx! {};
    };
    let name = state
        .configuration
        .configuration
        .display
        .name
        .to_string_lossy();
    rsx! {
        li {
            "data-testid": "viewed-room-rail-row",
            class: "tooltip-frame rounded-lg select-none",
            div { class: "flex items-center",
                // On a phone the rail replaces the chat: tapping the row goes back to it.
                button {
                    r#type: "button",
                    "data-testid": "viewed-room-rail-name",
                    "aria-current": "page",
                    class: "flex-1 min-w-0 text-left px-2.5 h-[34px] flex items-center rounded-lg text-[14.5px] bg-surface text-text font-semibold truncate",
                    onclick: move |_| crate::util::defer(move || *MOBILE_VIEW.write() = MobileView::Chat),
                    "{name}"
                }
                button {
                    r#type: "button",
                    "data-testid": "viewed-room-close",
                    class: "flex-shrink-0 mx-1 w-7 h-7 pointer-coarse:w-11 pointer-coarse:h-11 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                    title: CLOSE_LABEL,
                    "aria-label": CLOSE_LABEL,
                    onclick: move |_| close(),
                    "\u{00d7}"
                }
            }
        }
    }
}

/// The viewer header's description: markdown, one line collapsed, with the
/// member header's chevron when it does not fit (same classes, same overflow
/// check, same renderer; freenet/river#1077). Images are shown as text.
#[component]
fn ViewedRoomDescription(text: String) -> Element {
    use crate::components::conversation::{note_description_overflow, room_description_class};
    let html = use_memo(use_reactive!(|text| {
        crate::components::conversation::room_description_to_html(&text)
    }));
    let expanded = use_signal(|| false);
    let overflows = use_signal(|| false);
    // The overflow check reads the DOM, so it runs after the render that
    // changed the text or the expansion.
    use_effect(move || {
        let _ = html.read();
        let _ = expanded.read();
        let mut overflows = overflows;
        crate::util::defer(move || note_description_overflow(&mut overflows));
    });
    // Width changes do not change the text, so watch the column (as the
    // member header does) and remeasure.
    #[cfg(target_arch = "wasm32")]
    {
        use std::{cell::RefCell, rc::Rc};
        use wasm_bindgen::prelude::*;
        type Watch = (
            web_sys::Element,
            web_sys::ResizeObserver,
            Closure<dyn FnMut(js_sys::Array)>,
        );
        let watch = use_hook(|| Rc::new(RefCell::new(None::<Watch>)));
        {
            let watch = watch.clone();
            use_drop(move || {
                if let Some((_, observer, _)) = watch.borrow_mut().take() {
                    observer.disconnect();
                }
            });
        }
        use_effect(move || {
            let _ = html.read();
            let Some(column) = crate::components::conversation::header_column_element() else {
                return;
            };
            if watch
                .borrow()
                .as_ref()
                .is_some_and(|(attached, _, _)| attached == &column)
            {
                return;
            }
            if let Some((_, observer, _)) = watch.borrow_mut().take() {
                observer.disconnect();
            }
            let cb = Closure::wrap(Box::new(move |_: js_sys::Array| {
                crate::util::defer(move || note_description_overflow(&mut { overflows }));
            }) as Box<dyn FnMut(js_sys::Array)>);
            if let Ok(observer) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
                observer.observe(&column);
                *watch.borrow_mut() = Some((column, observer, cb));
            }
        });
    }
    let is_expanded = *expanded.read();
    let can_toggle = is_expanded || *overflows.read();
    let label = if is_expanded {
        "Hide room description"
    } else {
        "Show room description"
    };
    rsx! {
        div { class: "flex items-start gap-1 min-w-0",
            div {
                // The ids the shared overflow check looks up; the member
                // header is not on screen while the viewer is.
                id: "room-header-description",
                "data-testid": "viewed-room-description",
                "data-expanded": if is_expanded { "true" } else { "false" },
                class: room_description_class(is_expanded, can_toggle),
                dangerous_inner_html: "{html}",
            }
            if can_toggle {
                button {
                    r#type: "button",
                    "data-testid": "viewed-room-description-toggle",
                    class: "flex-shrink-0 inline-flex items-center justify-center w-6 h-6 -my-1.5 rounded-lg text-text-muted hover:text-accent hover:bg-surface transition-colors",
                    "aria-expanded": if is_expanded { "true" } else { "false" },
                    "aria-label": label,
                    title: label,
                    onclick: move |_| {
                        let next = !*expanded.peek();
                        crate::util::defer(move || { crate::util::try_set(expanded, next); });
                    },
                    if is_expanded {
                        {line_icon(CHEVRON_UP_ICON_PATH, 14)}
                    } else {
                        {line_icon(CHEVRON_DOWN_ICON_PATH, 14)}
                    }
                }
            }
        }
    }
}

#[component]
fn PublicRoomView(
    owner_vk: Option<ed25519_dalek::VerifyingKey>,
    state: ChatRoomStateV1,
) -> Element {
    let config = &state.configuration.configuration;
    let name = config.display.name.to_string_lossy();
    let description = config
        .display
        .description
        .as_ref()
        .map(|d| d.to_string_lossy())
        .filter(|d| !d.is_empty());
    let (note, offer_invitation) = composer_note(&state, owner_vk.as_ref());
    // Before the hue's fallible salt read (dioxus-signal-safety.md).
    crate::util::signal_guard::anchor();
    let rows = lines(
        &state,
        &viewed_name_tags(&state, owner_vk.as_ref()),
        &viewed_hues(&state, owner_vk.as_ref()),
    );
    let can_join = offers_join(&state);
    // As many as `member_names` lists, counted without reading any name.
    let member_count = usize::from(owner_vk.is_some()) + state.members.members.len();
    crate::util::signal_guard::anchor();
    let (queued, waiting_line) = match owner_vk {
        Some(o) => match JOIN.try_read() {
            Ok(j) => (
                j.queued_for(&o),
                solving_line(&j.phase_for(&o), j.raised_for(&o), false),
            ),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                (Vec::new(), None)
            }
        },
        None => (Vec::new(), None),
    };
    let last_queued = queued.len().saturating_sub(1);
    // Bring the newest row (or the waiting message) into view when the rows
    // change, as a joined room opens at its newest message, but leave a reader
    // who has scrolled up where they are (see `follow_to_end`).
    let queued_len = queued.len();
    let history_size = HistoryMark {
        rows: rows.len(),
        newest: rows.last().map(|l| l.id.clone()),
        queued: queued_len,
    };
    let mut end_el = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let handled = use_signal(|| None::<HistoryMark>);
    if handled.peek().as_ref() != Some(&history_size) {
        // Measured now, before this render's rows reach the page: the pane
        // still has the old content, so this says whether the reader was at
        // its end. (A scroll event would also fire when content is added.)
        let near = history_is_near_bottom();
        let history_size = history_size.clone();
        crate::util::defer(move || {
            // The pane may have closed since: its signals are then gone.
            let state = match (handled.try_peek(), end_el.try_peek()) {
                (Ok(previous), Ok(element)) => Some((previous.clone(), element.clone())),
                _ => None,
            };
            let Some((previous, element)) = state else {
                return;
            };
            if previous.as_ref() == Some(&history_size) {
                return;
            }
            crate::util::try_set(handled, Some(history_size.clone()));
            if follow_to_end(previous.map(|m| m.queued), history_size.queued, near) {
                if let Some(element) = element {
                    crate::util::safe_spawn_local(async move {
                        let _ = element.scroll_to(ScrollBehavior::Instant).await;
                    });
                }
            }
        });
    }

    rsx! {
        div { class: "flex-shrink-0 px-3 md:pl-5 md:pr-3 py-3 border-b border-border bg-panel",
            div { class: "flex items-center justify-between gap-2 md:gap-3",
                button {
                    r#type: "button",
                    class: "md:hidden flex-shrink-0 mr-1 p-2 min-w-11 min-h-11 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                    "aria-label": "Open room list",
                    onclick: move |_| crate::util::defer(move || *MOBILE_VIEW.write() = MobileView::Rooms),
                    {line_icon(MENU_ICON_PATH, 20)}
                }
                div { id: "room-header-column", class: "min-w-0 flex-1",
                    h2 {
                        class: "text-[16px] leading-6 font-semibold text-text truncate",
                        "data-testid": "viewed-room-name",
                        "{name}"
                    }
                    if let Some(description) = description {
                        ViewedRoomDescription { text: description }
                    }
                }
                button {
                    r#type: "button",
                    class: "md:hidden flex-shrink-0 px-2 min-h-11 rounded-lg text-xs text-text-muted hover:text-text hover:bg-surface transition-colors",
                    "data-testid": "viewed-room-members-button",
                    onclick: move |_| crate::util::defer(move || *MOBILE_VIEW.write() = MobileView::Members),
                    "{member_count_label(member_count)}"
                }
                span {
                    class: "hidden md:inline flex-shrink-0 text-xs text-text-muted",
                    "data-testid": "viewed-room-member-count",
                    "{member_count_label(member_count)}"
                }
                // The rail is hidden on a phone; its x is the way out on a wide
                // screen, this one on a narrow one.
                button {
                    r#type: "button",
                    "data-testid": "viewed-room-close-narrow",
                    class: "md:hidden flex-shrink-0 w-11 h-11 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                    title: CLOSE_LABEL,
                    "aria-label": CLOSE_LABEL,
                    onclick: move |_| close(),
                    "\u{00d7}"
                }
            }
        }
        div {
            class: "flex-1 overflow-y-auto min-h-0",
            "data-testid": "viewed-room-messages",
            id: HISTORY_PANE_ID,
            // The same centred column members see (`.conversation-column`).
            div { class: "py-4 conversation-column",
            div { class: "msg-history",
                if rows.is_empty() && queued.is_empty() {
                    p { class: "px-4 py-3 text-sm text-text-muted", "No messages yet." }
                }
                for (i, line) in rows.into_iter().enumerate() {
                    div {
                        key: "{i}",
                        class: "msg-row",
                        "data-testid": "viewed-room-message",
                        div { class: "msg-gutter",
                            div {
                                "aria-hidden": "true",
                                class: if line.hue.is_some() { "msg-avatar msg-avatar-hued" } else { "msg-avatar" },
                                style: avatar::avatar_style(line.hue),
                                "{avatar::initials(&line.author)}"
                            }
                        }
                        div { class: "msg-content relative min-w-0",
                            div { class: "flex flex-wrap items-baseline gap-x-2 mb-0.5 leading-5",
                                span { class: "text-[15px] font-bold text-text", "{line.author}"
                                    if let Some(tag) = line.author_tag.as_deref() {
                                        {crate::components::members::member_id_tag("viewed-room-author-id-tag", &line.author, tag)}
                                    }
                                }
                                span { class: "text-xs text-text-muted", "{line.when}" }
                            }
                            div {
                                class: "msg-body text-[15px] leading-[22px] text-text-message max-w-[76ch]",
                                // As in the joined room: paragraph and link styles, and a long
                                // URL breaks instead of leaving the column.
                                div {
                                    class: "prose prose-sm dark:prose-invert max-w-none [overflow-wrap:anywhere]",
                                    dangerous_inner_html: "{line.html}",
                                }
                            }
                        }
                    }
                }
                for (i, text) in queued.into_iter().enumerate() {
                    div {
                        key: "pending-{i}",
                        class: "msg-row opacity-60",
                        "data-testid": "viewed-room-pending-message",
                        div { class: "msg-gutter",
                            div { "aria-hidden": "true", class: "msg-avatar msg-avatar-self", "Y" }
                        }
                        div { class: "msg-content relative min-w-0",
                            div { class: "text-xs text-text-muted mb-0.5", "You, waiting to join" }
                            div { class: "msg-body text-[15px] leading-[22px] text-text-message whitespace-pre-wrap break-words", "{text}" }
                            // The delay, said once and quietly.
                            div {
                                class: "mt-0.5 text-xs text-text-muted",
                                "data-testid": "viewed-room-sending-notice",
                                span { "Sending in a moment\u{2026}" }
                                span { class: "block", "A short delay that helps keep the room free of spam." }
                                if i == last_queued {
                                    if let Some(line) = waiting_line.clone() {
                                        span {
                                            class: "block tabular-nums",
                                            "data-testid": "viewed-room-join-progress",
                                            "{line}"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                div {
                    "aria-hidden": "true",
                    onmounted: move |cx| {
                        // The pane opens at its newest message.
                        let element = cx.data();
                        end_el.set(Some(element.clone()));
                        crate::util::safe_spawn_local(async move {
                            let _ = element.scroll_to(ScrollBehavior::Instant).await;
                        });
                    },
                }
            }
            }
        }
        if can_join {
            if let Some(owner) = owner_vk {
                JoinComposer {
                    key: "{crate::public_room::owner_key_b58(&owner)}",
                    owner_vk: owner,
                    note: note.to_string(),
                    readmit: false,
                }
            }
        } else {
            // Nothing here can be filled in, so no box is drawn: the notice takes the
            // composer's place (freenet/river#1238).
            div { class: "border-t border-border",
                div { class: "px-3 md:px-5 py-3 conversation-column",
                    // Its own wrapper: `.conversation-column > *` resets a direct child's size.
                    div { class: "flex flex-wrap items-center justify-between gap-2 px-3 py-2 bg-surface border border-border rounded-lg",
                        p {
                            role: "status",
                            class: "text-sm text-text-secondary",
                            "data-testid": "viewed-room-composer-note",
                            "{note}"
                        }
                        if offer_invitation {
                            a {
                                "data-testid": "viewed-room-get-invitation",
                                class: "px-4 py-2 rounded-lg bg-accent text-white text-sm font-semibold hover:opacity-90 transition-opacity",
                                href: crate::components::first_steps::official_invite_href(),
                                target: "_blank",
                                rel: "noopener noreferrer",
                                "Get an invitation"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// How the display-name prompt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NameAnswer {
    /// Escape: nothing is sent and the text stays in the box.
    Cancel,
    /// Enter or Continue: send now; `None` keeps the generated default.
    Send(Option<String>),
}

/// Where Tab (or Shift+Tab) goes next in the name dialog: the field, then
/// Continue (skipped while it is disabled), then Cancel, round again.
fn next_dialog_focus(current: &str, continue_disabled: bool, backwards: bool) -> &'static str {
    let order: &[&'static str] = if continue_disabled {
        &[NICKNAME_FIELD_ID, NICKNAME_CANCEL_ID]
    } else {
        &[NICKNAME_FIELD_ID, NICKNAME_CONTINUE_ID, NICKNAME_CANCEL_ID]
    };
    let at = order.iter().position(|id| *id == current).unwrap_or(0);
    let next = if backwards {
        (at + order.len() - 1) % order.len()
    } else {
        (at + 1) % order.len()
    };
    order[next]
}

/// The id of the control that has focus, if any.
fn focused_id() -> String {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .map(|e| e.id())
        .unwrap_or_default()
}

const NICKNAME_CONTINUE_ID: &str = "viewed-room-nickname-continue-button";
const NICKNAME_CANCEL_ID: &str = "viewed-room-nickname-cancel-button";
const NICKNAME_FIELD_ID: &str = "viewed-room-nickname-field";

/// The room's current members and their names, and the reader's own member
/// id, for the join prompt to refuse a name in use. Read
/// from the reader's own copy of the room for a member being re-admitted, or
/// from the viewed room's public state for a visitor; also from the public
/// state when the reader's copy holds no members yet. `None` when neither can
/// be read for this render, which asks for another render; the join checks the
/// name again before it signs anything.
fn names_in_use(
    owner_vk: &VerifyingKey,
) -> Option<(
    std::rc::Rc<crate::util::name_collision::RoomNames>,
    Option<MemberId>,
)> {
    use crate::util::name_collision::{render_again_after_busy_read, room_names};
    match ROOMS.try_read() {
        Ok(rooms) => {
            if let Some(room) = rooms.map.get(owner_vk).filter(|room| {
                !room.room_state.members.members.is_empty()
                    || !room.room_state.member_info.member_info.is_empty()
            }) {
                return Some((
                    room_names(&room.room_state, owner_vk, &room.secrets),
                    room.self_member_id(),
                ));
            }
        }
        Err(_) => {
            render_again_after_busy_read();
            return None;
        }
    }
    match VIEWED_ROOM.try_read() {
        Ok(viewed) => match viewed.as_ref() {
            Some(ViewedRoom {
                owner_vk: Some(o),
                status: ViewedRoomStatus::Public(state),
                ..
            }) if o == owner_vk => Some((room_names(state, owner_vk, &HashMap::new()), None)),
            _ => None,
        },
        Err(_) => {
            render_again_after_busy_read();
            None
        }
    }
}

/// The viewed room's configuration, for the join prompt to refuse a name
/// longer than its owner allows. `None` when it cannot be read for this render,
/// which asks for another render; the join checks the limit again before it
/// signs anything.
fn viewed_config(owner_vk: &VerifyingKey) -> Option<Configuration> {
    match VIEWED_ROOM.try_read() {
        Ok(viewed) => match viewed.as_ref() {
            Some(ViewedRoom {
                owner_vk: Some(o),
                status: ViewedRoomStatus::Public(state),
                ..
            }) if o == owner_vk => Some(state.configuration.configuration.clone()),
            _ => None,
        },
        Err(_) => {
            crate::util::name_collision::render_again_after_busy_read();
            None
        }
    }
}

/// What a confirmed name means: the default itself, or nothing, is "no
/// choice", so the join keeps whatever default its own key gives.
fn name_choice(default: &str, typed: &str) -> Option<String> {
    let typed = typed.trim();
    if typed.is_empty() || typed == default {
        None
    } else {
        Some(typed.to_string())
    }
}

/// The prompt shown at a visitor's first message: one display name, filled
/// with the generated default. Continue or Enter keeps what is in the box;
/// Escape keeps the default. It never holds up the proof of work.
#[component]
fn NicknamePrompt(
    default: String,
    on_done: EventHandler<NameAnswer>,
    /// The room's current members and the reader's own member id
    /// (`names_in_use`): a name another member uses is refused here.
    #[props(default)]
    taken: Option<(
        std::rc::Rc<crate::util::name_collision::RoomNames>,
        Option<MemberId>,
    )>,
    /// The room's configuration (`viewed_config`): a name longer than it
    /// allows is refused here.
    #[props(default)]
    config: Option<Configuration>,
) -> Element {
    let mut nickname = use_signal({
        let default = default.clone();
        move || default
    });
    // Focus is kept inside the dialog: the two controls take turns on Tab.
    let mut input_el = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let mut button_el = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let mut cancel_el = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let on_cancel_nick = use_callback(move |_| on_done.call(NameAnswer::Cancel));
    let has_emoji = contains_hidden_chars(&nickname.read());
    // The name is posted without the spaces around it (`name_choice`).
    let too_long = config.as_ref().and_then(|config| {
        river_core::room_state::member_info::nickname_refusal(nickname.read().trim().len(), config)
    });
    let taken = taken.as_ref().and_then(|(names, me)| {
        crate::util::name_collision::nickname_refusal(names, &nickname.read(), *me)
    });
    let invalid = has_emoji || too_long.is_some() || taken.is_some();
    let disabled = invalid || nickname.read().trim().is_empty();
    rsx! {
        div {
            // The layer scrolls and the dialog centres with `m-auto`, which
            // centres when it fits and top-aligns when it does not, so on a
            // short screen (a phone with the keyboard up) every control can
            // be scrolled to and tapped instead of being clipped.
            class: "fixed inset-0 z-50 flex overflow-y-auto overscroll-contain p-4",
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "viewed-room-nickname-modal".to_string(),
                on_close: Some(on_cancel_nick),
                // `on_nickname` explicitly returns focus to `viewed-room-composer`
                // rather than the Send button that triggered the prompt.
                restore_focus: false,
            }
            div { class: "fixed inset-0 bg-black/50" }
            div {
                id: "viewed-room-nickname-modal",
                "data-testid": "viewed-room-nickname-modal",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "viewed-room-nickname-title",
                "aria-describedby": "viewed-room-nickname-text",
                tabindex: "-1",
                class: "relative z-10 w-full max-w-md m-auto bg-panel rounded-xl shadow-xl border border-border",
                // Enter submits when not on Cancel/Continue; Tab stays inside
                // the dialog; DialogA11yGuard handles Escape and out-of-dialog Tab.
                onkeydown: {
                    let default = default.clone();
                    move |evt: KeyboardEvent| match evt.key() {
                        Key::Enter
                            if !disabled
                                && focused_id() != NICKNAME_CONTINUE_ID
                                && focused_id() != NICKNAME_CANCEL_ID =>
                        {
                            evt.prevent_default();
                            let name = nickname.peek().clone();
                            on_done.call(NameAnswer::Send(name_choice(&default, &name)));
                        }
                        Key::Tab => {
                            evt.prevent_default();
                            // From the control that really has focus, so a click
                            // inside the dialog cannot leave this out of step.
                            let target = match next_dialog_focus(
                                &focused_id(),
                                disabled,
                                evt.modifiers().shift(),
                            ) {
                                NICKNAME_CONTINUE_ID => button_el.peek().clone(),
                                NICKNAME_CANCEL_ID => cancel_el.peek().clone(),
                                _ => input_el.peek().clone(),
                            };
                            if let Some(el) = target {
                                crate::util::safe_spawn_local(async move {
                                    let _ = el.set_focus(true).await;
                                });
                            }
                        }
                        _ => {}
                    }
                },
                div { class: "p-6",
                    h2 {
                        id: "viewed-room-nickname-title",
                        class: "text-base font-semibold text-text mb-1",
                        "Pick a name to show next to your message"
                    }
                    p {
                        id: "viewed-room-nickname-text",
                        class: "text-[13px] text-text-muted mb-4",
                        "Your message is ready and will send as soon as you continue."
                    }
                    div { class: "mb-4",
                        label {
                            r#for: "viewed-room-nickname-field",
                            class: "block text-sm font-medium text-text mb-1",
                            "Your display name"
                        }
                        input {
                            id: NICKNAME_FIELD_ID,
                            "data-testid": "viewed-room-nickname-input",
                            class: if invalid {
                                "w-full px-3 py-2 bg-surface border border-danger rounded-lg text-text placeholder-text-muted focus:outline-none focus:ring-2 focus:ring-danger focus:border-transparent"
                            } else {
                                "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text placeholder-text-muted focus:outline-none focus:border-text-muted"
                            },
                            "aria-invalid": if invalid { "true" } else { "false" },
                            r#type: "text",
                            value: "{nickname}",
                            onmounted: move |cx| {
                                let element = cx.data();
                                input_el.set(Some(element.clone()));
                                crate::util::safe_spawn_local(async move {
                                    let _ = element.set_focus(true).await;
                                });
                            },
                            oninput: move |evt| nickname.set(evt.value()),
                            placeholder: "Your name (e.g. Alex)",
                        }
                        if has_emoji {
                            p { class: "mt-1 text-xs text-danger", role: "alert", "{EMOJI_REJECTION_MESSAGE}" }
                        }
                        if let Some(too_long) = too_long {
                            p {
                                "data-testid": "viewed-room-nickname-length-error",
                                class: "mt-1 text-xs text-danger",
                                role: "alert",
                                "{too_long}"
                            }
                        }
                        if let Some(taken) = taken {
                            p {
                                "data-testid": "viewed-room-nickname-taken-error",
                                class: "mt-1 text-xs text-danger",
                                role: "alert",
                                "{taken}"
                            }
                        }
                        p { class: "mt-2 text-xs text-text-muted",
                            "Enter or Continue sends it. Cancel keeps your message in the box."
                        }
                    }
                    div { class: "flex gap-3",
                        button {
                            r#type: "button",
                            id: NICKNAME_CONTINUE_ID,
                            "data-testid": "viewed-room-nickname-continue",
                            class: "px-4 py-2 min-h-11 bg-surface hover:bg-surface-hover border border-border-hover text-text font-medium rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                            disabled,
                            onmounted: move |cx| button_el.set(Some(cx.data())),
                            onclick: {
                                let default = default.clone();
                                move |_| {
                                    let name = nickname.peek().clone();
                                    on_done.call(NameAnswer::Send(name_choice(&default, &name)));
                                }
                            },
                            "Continue"
                        }
                        button {
                            r#type: "button",
                            id: NICKNAME_CANCEL_ID,
                            "data-testid": "viewed-room-nickname-cancel",
                            class: "px-4 py-2 min-h-11 text-text-secondary hover:text-text rounded-lg transition-colors",
                            onmounted: move |cx| cancel_el.set(Some(cx.data())),
                            onclick: move |_| on_done.call(NameAnswer::Cancel),
                            "Cancel"
                        }
                    }
                }
            }
        }
    }
}

/// How close to the end of the history, in pixels, still counts as reading
/// the newest messages.
const NEAR_BOTTOM_PX: f64 = 80.0;

/// The DOM id of the history pane.
const HISTORY_PANE_ID: &str = "viewed-room-history-pane";

/// Whether the history pane, as it is on the page now, is scrolled to its end.
/// True when it is not on the page yet.
fn history_is_near_bottom() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(HISTORY_PANE_ID))
        .map(|el| {
            is_near_bottom(
                el.scroll_top() as f64,
                el.scroll_height() as f64,
                el.client_height() as f64,
            )
        })
        .unwrap_or(true)
}

/// Whether the history pane is scrolled to (or within [`NEAR_BOTTOM_PX`] of)
/// its end.
fn is_near_bottom(scroll_top: f64, scroll_height: f64, client_height: f64) -> bool {
    scroll_height - scroll_top - client_height <= NEAR_BOTTOM_PX
}

/// What the history pane shows, for telling that it changed. The newest
/// message's identity is part of it because a full window drops the oldest
/// message as a new one arrives, leaving the row count unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryMark {
    rows: usize,
    newest: Option<String>,
    queued: usize,
}

/// Whether a change to the history should scroll to its end. Always on first
/// render (the pane opens at the newest message); when the visitor's own
/// waiting message has just appeared; otherwise only if the reader is already
/// at the end, so someone reading older messages is not moved by a new one.
/// `previous_queued` is the waiting-message count at the last change, `None`
/// before the first.
fn follow_to_end(previous_queued: Option<usize>, queued: usize, near_bottom: bool) -> bool {
    match previous_queued {
        None => true,
        Some(before) => queued > before || near_bottom,
    }
}

/// The line shown while the work for a join is running. A re-admitted member
/// keeps the re-join wording; a visitor's line sits under the queued message
/// and uses plain words. The percentage is always present and padded, so the
/// line does not change length when the first progress arrives and move Cancel
/// under a pointer that is already on its way down.
fn solving_line(phase: &JoinPhase, raised: bool, readmit: bool) -> Option<String> {
    let JoinPhase::Solving { tried, expected } = phase else {
        return None;
    };
    let pct = if *expected > 0.0 {
        ((*tried as f64 / expected) * 100.0).min(99.0) as u32
    } else {
        0
    };
    Some(match (readmit, raised) {
        (true, true) => {
            "Room security was raised; confirming you're human. You can keep writing.".to_string()
        }
        (true, false) => format!(
            "Rejoining: proving you are not a bot (about\u{a0}{pct:\u{a0}>2}%). You can keep writing. Keep this tab open: a phone may pause a hidden tab."
        ),
        (false, true) => format!(
            "The room asked for a longer wait while you were queued ({pct:\u{a0}>3}%). Keep this tab open: a phone may pause a hidden tab."
        ),
        (false, false) => format!(
            "{pct:\u{a0}>3}% done. Keep this tab open: a phone may pause a hidden tab."
        ),
    })
}

/// The composer of a public room that admits by proof of work. A visitor just
/// types and sends: the proof starts on the first focus or keystroke, and a
/// message sent before it is done waits, shown as pending above, and posts
/// when it completes. A member the room pruned (`readmit`) rejoins the same
/// way: the proof starts on their first keystroke, and their next message
/// rejoins. After Cancel, typing does not start it again until Send, or until
/// the user leaves the room and comes back.
#[component]
pub(crate) fn JoinComposer(
    owner_vk: ed25519_dalek::VerifyingKey,
    note: String,
    #[props(default = false)] readmit: bool,
) -> Element {
    // Keyed by room: dropped when the user moves to another room.
    use_drop(move || public_join::forget_cancel(owner_vk));
    let mut draft = use_signal(String::new);
    // The display-name prompt: `Some(default)` while it is open. Asked once
    // per composer, at the first message. The message waits (`hold_send`) for
    // the answer while the proof runs on behind the prompt, so nothing is
    // posted under the default name before the visitor has answered.
    let mut nick_prompt = use_signal(|| None::<String>);
    let mut nick_asked = use_signal(|| false);
    let mut hold_send = use_signal(|| false);
    // Focus goes back to the composer when the prompt closes.
    let mut composer_el = use_signal(|| None::<std::rc::Rc<MountedData>>);

    // Text handed back after a failure, cancel or close returns to the draft in
    // front of what was typed since. The text is taken from the join itself,
    // so a second run of this effect finds nothing to take.
    use_effect(move || {
        crate::util::signal_guard::anchor();
        let has = match JOIN.try_read() {
            Ok(j) => j.has_returned_for(&owner_vk),
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
        };
        if has {
            if let Some(back) = public_join::take_returned(&owner_vk) {
                let current = draft.peek().clone();
                let restored = public_join::restore_draft(&current, Some(&back));
                public_join::note_draft(owner_vk, &restored);
                draft.set(restored);
            }
        }
    });

    let (phase, queued_here, notice, raised) = match JOIN.try_read() {
        Ok(j) => (
            j.phase_for(&owner_vk),
            j.queued_for(&owner_vk),
            j.notice_for(&owner_vk),
            j.raised_for(&owner_vk),
        ),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            (JoinPhase::Idle, Vec::new(), None, false)
        }
    };
    let can_send = !draft.read().trim().is_empty() && phase != JoinPhase::Submitting;

    // The name chosen was taken by someone else, or the room's limit lowered
    // below it, while the proof ran: the next Send asks for a name again.
    let ask_again = matches!(&phase, JoinPhase::Failed(f) if f.asks_for_name());

    // Sends the draft now.
    let mut do_send = move || {
        let text = draft.peek().clone();
        if text.trim().is_empty() {
            return;
        }
        public_join::note_draft(owner_vk, "");
        draft.set(String::new());
        crate::util::defer(move || public_join::send(owner_vk, text));
    };
    let mut send = move || {
        // The prompt is open: this Enter came before focus reached it. The
        // text waits for the answer.
        if nick_prompt.peek().is_some() {
            return;
        }
        if draft.peek().trim().is_empty() {
            return;
        }
        if !readmit && (ask_again || !*nick_asked.peek()) {
            // A failed or cancelled start leaves no key; make one so the
            // prompt can be prefilled.
            if public_join::default_nickname().is_none() {
                public_join::ensure_started(owner_vk);
            }
            if let Some(default) = public_join::default_nickname() {
                nick_asked.set(true);
                nick_prompt.set(Some(default));
                // The proof keeps running behind the prompt; the text is not
                // queued until it is answered, so a proof that finishes first
                // cannot post under the default name.
                hold_send.set(true);
                return;
            }
        }
        do_send();
    };
    let on_nickname = move |answer: NameAnswer| {
        nick_prompt.set(None);
        if let Some(el) = composer_el.peek().clone() {
            crate::util::safe_spawn_local(async move {
                let _ = el.set_focus(true).await;
            });
        }
        match answer {
            NameAnswer::Cancel => {
                // Nothing was sent: the text is still in the box, and the next
                // Send asks again. The proof may keep running.
                hold_send.set(false);
                nick_asked.set(false);
            }
            NameAnswer::Send(name) => {
                public_join::set_nickname(name);
                if *hold_send.peek() {
                    hold_send.set(false);
                    do_send();
                }
            }
        }
    };

    // A visitor's first interaction starts the proof. A re-admitted member's
    // starts on their first keystroke (`oninput`), so the note that explains
    // the prune stays up until they start writing.
    let wake = move || {
        if !readmit {
            crate::util::defer(move || public_join::start_on_interaction(owner_vk));
        }
    };

    let retryable = matches!(&phase, JoinPhase::Failed(f) if f.retryable());
    let solving = matches!(phase, JoinPhase::Solving { .. });
    // The line under the composer. A visitor's progress sits under the
    // pending message; here they get only the notice and Cancel. A
    // re-admitted member keeps the wording of the re-join.
    let (status_testid, status) = if readmit {
        match &phase {
            JoinPhase::Idle => ("viewed-room-join-idle", note.clone()),
            // The room raised what it asks of newcomers: say so, as an explanation.
            JoinPhase::Solving { .. } => (
                "viewed-room-join-progress",
                solving_line(&phase, raised, true).unwrap_or_default(),
            ),
            JoinPhase::Ready => (
                "viewed-room-join-ready",
                "Ready. Your next message rejoins the room.".to_string(),
            ),
            JoinPhase::Submitting => ("viewed-room-join-submitting", "Posting...".to_string()),
            JoinPhase::Failed(f) => ("viewed-room-join-error", f.message()),
        }
    } else {
        match &phase {
            JoinPhase::Failed(f) => ("viewed-room-join-error", f.message()),
            // What the first message does, so Send is not a surprise. The
            // proof starts on focus, so it shows while that runs too, until a
            // message is on its way (then the pending message says what happens).
            JoinPhase::Submitting => ("viewed-room-composer-note", String::new()),
            _ if !queued_here.is_empty() => ("viewed-room-composer-note", String::new()),
            _ => ("viewed-room-composer-note", note.clone()),
        }
    };
    let show_cancel = solving && (readmit || !queued_here.is_empty());
    let show_status_line = !status.is_empty() || notice.is_some() || show_cancel;
    // Only a failure that trying again can fix offers a button: the proof
    // otherwise starts by itself when the person writes.
    let show_retry = retryable;

    // A re-admitted member's messages wait here: they are not in the room yet.
    let pending = if readmit { queued_here } else { Vec::new() };

    rsx! {
        if let Some(default) = nick_prompt.read().clone() {
            NicknamePrompt {
                default,
                on_done: on_nickname,
                taken: names_in_use(&owner_vk),
                config: viewed_config(&owner_vk),
            }
        }
        div { class: "border-t border-border",
        div { class: "px-3 md:px-5 py-3 conversation-column",
        div {
            for (i, text) in pending.into_iter().enumerate() {
                div {
                    key: "readmit-{i}",
                    class: "mb-2 opacity-60 text-sm whitespace-pre-wrap break-words",
                    "data-testid": "readmit-pending-message",
                    "{text}"
                }
            }
            div { class: "flex items-end gap-2",
                textarea {
                    class: "flex-1 px-3 py-2 bg-surface border border-border rounded-lg text-sm text-text",
                    "data-testid": "viewed-room-composer",
                    "aria-label": "Message",
                    rows: "1",
                    placeholder: "Write a message",
                    value: "{draft}",
                    onmounted: move |cx| composer_el.set(Some(cx.data())),
                    onfocus: move |_| wake(),
                    oninput: move |evt| {
                        let value = evt.value();
                        public_join::note_draft(owner_vk, &value);
                        if readmit && !value.trim().is_empty() {
                            crate::util::defer(move || {
                                public_join::start_readmit_on_interaction(owner_vk)
                            });
                        }
                        draft.set(value);
                        wake();
                    },
                    onkeydown: move |evt| {
                        if evt.key() == Key::Enter && !evt.modifiers().shift() {
                            evt.prevent_default();
                            send();
                        }
                    },
                }
                if show_retry {
                    button {
                        r#type: "button",
                        "data-testid": "viewed-room-join",
                        class: "flex-shrink-0 px-3 py-2 bg-surface hover:bg-surface-hover border border-border rounded-lg text-text text-sm transition-colors",
                        onclick: move |_| {
                            crate::util::defer(move || {
                                if readmit {
                                    public_join::start_readmit(owner_vk)
                                } else {
                                    public_join::start(owner_vk)
                                }
                            });
                        },
                        "Try again"
                    }
                }
                button {
                    r#type: "button",
                    "data-testid": "viewed-room-send",
                    class: "flex-shrink-0 px-3 py-2 bg-accent text-white rounded-lg text-sm disabled:opacity-50",
                    disabled: !can_send,
                    onclick: move |_| send(),
                    "Send"
                }
            }
            if show_status_line {
                p {
                    class: "mt-2 text-xs text-text-muted flex items-center gap-2 tabular-nums",
                    "data-testid": "{status_testid}",
                    "{status}"
                    if let Some(notice) = notice {
                        span { "data-testid": "viewed-room-join-notice", "{notice}" }
                    }
                    if show_cancel {
                        button {
                            r#type: "button",
                            "data-testid": "viewed-room-join-cancel",
                            class: "underline text-text-secondary",
                            onclick: move |_| crate::util::defer(public_join::cancel),
                            "Cancel"
                        }
                    }
                }
            }
        }
        }
        }
    }
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn a_reconnect_survives_a_busy_signal_and_a_busy_signal_is_not_a_reconnect() {
        let edge = ConnectEdge::default();
        assert!(!edge.note(false) && !edge.take(), "not connected");
        // The pass that sees the connect stops at a busy signal: no `take`.
        assert!(edge.note(true));
        assert!(!edge.note(true), "the re-run is not a second connect");
        assert!(edge.take(), "but still has the first to act on");
        // Steady connection: passes that stop early owe nothing afterwards.
        edge.note(true);
        edge.note(true);
        assert!(!edge.take(), "no reconnect happened");
        // Dropped before it was acted on: only the next connect counts.
        edge.note(false);
        edge.note(true);
        edge.note(false);
        assert!(!edge.take());
        assert!(edge.note(true) && edge.take());
    }

    #[test]
    fn a_full_window_that_drops_the_oldest_still_counts_as_changed() {
        let before = HistoryMark {
            rows: 100,
            newest: Some("m99".into()),
            queued: 0,
        };
        let after = HistoryMark {
            rows: 100,
            newest: Some("m100".into()),
            queued: 0,
        };
        assert_ne!(before, after, "same row count, new newest message");
        assert!(
            follow_to_end(Some(0), 0, true),
            "a reader at the end follows it"
        );
        assert!(
            !follow_to_end(Some(0), 0, false),
            "a reader scrolled up stays"
        );
    }

    #[test]
    fn tab_goes_field_continue_cancel_and_round() {
        assert_eq!(
            next_dialog_focus(NICKNAME_FIELD_ID, false, false),
            NICKNAME_CONTINUE_ID
        );
        assert_eq!(
            next_dialog_focus(NICKNAME_CONTINUE_ID, false, false),
            NICKNAME_CANCEL_ID
        );
        assert_eq!(
            next_dialog_focus(NICKNAME_CANCEL_ID, false, false),
            NICKNAME_FIELD_ID
        );
        assert_eq!(
            next_dialog_focus(NICKNAME_FIELD_ID, false, true),
            NICKNAME_CANCEL_ID
        );
        assert_eq!(
            next_dialog_focus(NICKNAME_FIELD_ID, true, false),
            NICKNAME_CANCEL_ID
        );
        assert_eq!(next_dialog_focus("", false, false), NICKNAME_CONTINUE_ID);
    }

    #[test]
    fn a_reader_scrolled_up_is_not_moved_by_a_new_message() {
        assert!(
            follow_to_end(None, 0, false),
            "the first render opens at the newest"
        );
        assert!(!follow_to_end(Some(0), 0, false));
        assert!(follow_to_end(Some(0), 0, true), "at the bottom it follows");
        assert!(
            follow_to_end(Some(0), 1, false),
            "the visitor's own waiting message is brought into view"
        );
        assert!(
            !follow_to_end(Some(1), 0, false),
            "a message leaving the queue does not move a reader"
        );
    }

    #[test]
    fn near_the_bottom_means_within_the_threshold() {
        assert!(is_near_bottom(900.0, 1500.0, 600.0));
        assert!(is_near_bottom(900.0 - NEAR_BOTTOM_PX, 1500.0, 600.0));
        assert!(!is_near_bottom(0.0, 1500.0, 600.0));
        assert!(
            is_near_bottom(0.0, 500.0, 600.0),
            "a short history is at its end"
        );
    }

    #[test]
    fn the_default_or_nothing_is_no_choice() {
        assert_eq!(name_choice("Vapor Daylight", "Vapor Daylight"), None);
        assert_eq!(name_choice("Vapor Daylight", "  "), None);
        assert_eq!(
            name_choice("Vapor Daylight", " Quinn "),
            Some("Quinn".into())
        );
    }

    #[test]
    fn the_member_count_reads_as_a_number_of_members() {
        assert_eq!(member_count_label(1), "1 member");
        assert_eq!(member_count_label(0), "0 members");
        assert_eq!(member_count_label(12), "12 members");
    }
}

#[cfg(test)]
mod rejoin_wording_tests {
    use super::*;

    /// A pruned member rejoining is told the same thing here and in the desktop
    /// app (`apps/river-app/src/chat/conversation.rs`, `rejoin_note`). This side
    /// runs on every pull request, so a change to either copy fails here.
    #[test]
    fn rejoin_progress_is_worded_as_in_the_desktop_app() {
        // The progress clause of the line, with the padding (non-breaking
        // spaces that keep its width steady) read as one space.
        let clause = |pct: u64| {
            let solving = JoinPhase::Solving {
                tried: pct,
                expected: 100.0,
            };
            let line = solving_line(&solving, false, true).unwrap();
            let clause = &line[..=line.find(')').expect("a (percent) clause")];
            clause
                .split('\u{a0}')
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let template = clause(42).replace("42", "{percent}");
        let desktop = include_str!("../../../apps/river-app/src/chat/conversation.rs");
        assert!(
            desktop.contains(&format!("\"{template}\"")),
            "the desktop app no longer says {template:?}"
        );
        // Padded single digits read the same as the desktop's.
        assert_eq!(clause(7), template.replace("{percent}", "7"));
    }
}

#[cfg(test)]
mod load_state_tests {
    use super::*;

    #[test]
    fn only_a_load_still_in_progress_holds_the_viewers_answer() {
        assert!(!load_settled(RoomsLoadState::Loading));
        assert!(!load_settled(RoomsLoadState::Migrating));
        assert!(load_settled(RoomsLoadState::Loaded));
        assert!(
            load_settled(RoomsLoadState::LoadFailed),
            "a failed load must not hold a visitor's answer forever"
        );
    }
}

#[cfg(test)]
mod description_tests {
    /// freenet/river#1077: the viewer header showed the description as plain
    /// text, so markdown links appeared as `[label](url)`. The header must
    /// render it with the same renderer as the member header, as HTML.
    #[test]
    fn public_viewer_renders_the_description_as_markdown() {
        let src = include_str!("viewed_room.rs");
        let start = src.find("fn ViewedRoomDescription(").expect("component");
        let end = src.find("fn PublicRoomView(").expect("PublicRoomView");
        let comp = &src[start..end];
        assert!(comp.contains("room_description_to_html("));
        assert!(comp.contains("dangerous_inner_html: \"{html}\""));
        // The member header's one-line clamp and chevron, not a private copy
        // of its classes.
        assert!(comp.contains("room_description_class(is_expanded, can_toggle)"));
        assert!(comp.contains("note_description_overflow("));
        assert!(comp.contains("viewed-room-description-toggle"));
        assert!(comp.contains("ResizeObserver::new"));
        let view = &src[end..];
        let view = &view[..view.find("\n#[cfg(test)]").unwrap_or(view.len())];
        assert!(view.contains("ViewedRoomDescription { text: description }"));
        assert!(
            !view.contains("\"{description}\" }"),
            "description shown as text"
        );
    }
}

#[cfg(test)]
mod author_name_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::member::{AuthorizedMember, Member};
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};

    /// A fetched state is shown as it arrived, and may hold two records for one
    /// member. The name on a message must come from the same record as the name
    /// in the member list, whichever record is first.
    #[test]
    fn a_message_shows_the_name_the_member_list_shows() {
        let owner_sk = SigningKey::from_bytes(&[1u8; 32]);
        let owner = MemberId::from(owner_sk.verifying_key());
        let member_sk = SigningKey::from_bytes(&[2u8; 32]);
        let member = Member {
            owner_member_id: owner,
            invited_by: owner,
            member_vk: member_sk.verifying_key(),
        };
        let author = member.id();
        let record = |version, name: &str| {
            AuthorizedMemberInfo::new_with_member_key(
                MemberInfo::new_public(author, version, name.to_string()),
                &member_sk,
            )
        };
        let (old, new) = (record(1, "Old Name"), record(2, "New Name"));

        for records in [vec![old.clone(), new.clone()], vec![new, old]] {
            let mut state = ChatRoomStateV1::default();
            state.members.members = vec![AuthorizedMember::new(member.clone(), &owner_sk)];
            state.member_info.member_info = records;
            state
                .recent_messages
                .messages
                .push(AuthorizedMessageV1::new(
                    MessageV1 {
                        room_owner: owner,
                        author,
                        time: UNIX_EPOCH.into(),
                        content: RoomMessageBody::public("hello".to_string()),
                    },
                    &member_sk,
                ));

            let shown = lines(&state, &Default::default(), &|_| None);
            let authors: Vec<&str> = shown.iter().map(|l| l.author.as_str()).collect();
            assert_eq!(authors, ["New Name"]);
            // No owner key: the avatar colours it brings need a running app.
            assert_eq!(member_names(&state, None)[0].0, "New Name");
        }
    }
}
