//! The Mentions & Replies inbox: the `@` button in the rail and the phone
//! header, and the dialog it opens. The data is [`crate::mentions_log`].

use crate::components::app::chat_delegate::save_rooms_to_delegate;
use crate::components::app::{MobileView, CURRENT_ROOM, MOBILE_VIEW, ROOMS};
use crate::components::back_to_chat::CountBadge;
use crate::components::conversation::PENDING_MESSAGE_JUMP;
use crate::mentions_log::{
    mark_read, whereabouts, MentionItem, Whereabouts, MENTIONS_LOG, MENTIONS_OPEN,
};
use crate::room_data::CurrentRoom;
use crate::util::signal_guard;
use crate::util::{local_message_date, local_today};
use dioxus::logger::tracing::error;
use dioxus::prelude::*;
use dioxus_free_icons::icons::fa_solid_icons::{FaAt, FaXmark};
use dioxus_free_icons::Icon;
use ed25519_dalek::VerifyingKey;

/// The inbox badge's count. Anchors and nudges itself, so a component or memo
/// may call it.
fn unread_badge_count() -> usize {
    signal_guard::anchor();
    let Ok(log) = MENTIONS_LOG.try_read() else {
        signal_guard::schedule_nudge();
        return 0;
    };
    let Ok(rooms) = ROOMS.try_read() else {
        signal_guard::schedule_nudge();
        return 0;
    };
    log.unread_badge(&rooms)
}

/// The `@` button that opens the inbox.
#[component]
pub fn MentionsInboxButton(testid: &'static str, class: &'static str) -> Element {
    let unread = use_memo(unread_badge_count);
    let label = match unread() {
        0 => "Mentions and replies".to_string(),
        n => format!("Mentions and replies, {n} unread"),
    };
    rsx! {
        button {
            r#type: "button",
            "data-testid": testid,
            class: "relative flex-shrink-0 p-2 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors {class}",
            title: "Mentions and replies",
            "aria-label": "{label}",
            "aria-haspopup": "dialog",
            onclick: move |_| crate::util::defer(|| *MENTIONS_OPEN.write() = true),
            Icon { icon: FaAt, width: 16, height: 16 }
            CountBadge { count: unread(), position: "top-0 right-0", testid: "mentions-unread-badge" }
        }
    }
}

fn close() {
    crate::util::defer(|| *MENTIONS_OPEN.write() = false);
}

/// Open the item's room and jump to its message. Having it on screen is what
/// marks it read, so a jump that fails leaves it unread.
fn open_item(item: MentionItem) {
    let Ok(room) = VerifyingKey::from_bytes(&item.room) else {
        return;
    };
    crate::util::defer(move || {
        *MENTIONS_OPEN.write() = false;
        *CURRENT_ROOM.write() = CurrentRoom {
            owner_key: Some(room),
        };
        // Leave a public room being viewed read-only, and Discover.
        crate::public_room::close_now();
        *MOBILE_VIEW.write() = MobileView::Chat;
        *PENDING_MESSAGE_JUMP.write() = Some((room, format!("{:?}", item.message.0)));
        spawn(async move {
            if let Err(e) = save_rooms_to_delegate().await {
                error!("Failed to save current room selection: {}", e);
            }
        });
    });
}

/// Always mounted; renders nothing while closed.
#[component]
pub fn MentionsInbox() -> Element {
    if !*MENTIONS_OPEN.read() {
        return rsx! {};
    }
    rsx! { MentionsPanel {} }
}

/// The open inbox. Mounted per opening, so its tab starts afresh.
#[component]
fn MentionsPanel() -> Element {
    // `None` until the user picks a tab: Unread if there is anything unread
    // when the inbox opens, else All recent.
    let picked = use_signal(|| None::<bool>);
    let on_close = use_callback(move |_| close());
    let opened_on_all = use_hook(|| {
        MENTIONS_LOG
            .try_peek()
            .is_ok_and(|log| !log.items.iter().any(MentionItem::is_unread))
    });
    let show_all = picked().unwrap_or(opened_on_all);

    signal_guard::anchor();
    let items: Vec<MentionItem> = match MENTIONS_LOG.try_read() {
        Ok(log) => log.items.clone(),
        Err(_) => {
            signal_guard::schedule_nudge();
            Vec::new()
        }
    };
    let unread = items.iter().filter(|item| item.is_unread()).count();
    let shown: Vec<MentionItem> = items
        .into_iter()
        .filter(|item| show_all || item.is_unread())
        .collect();
    let rows: Vec<(MentionItem, Whereabouts, String)> = match ROOMS.try_read() {
        Ok(rooms) => {
            let places = whereabouts(&shown, &rooms);
            shown
                .into_iter()
                .zip(places)
                .map(|(item, place)| {
                    let room = VerifyingKey::from_bytes(&item.room)
                        .ok()
                        .and_then(|vk| rooms.map.get(&vk))
                        .map(|room| room.display_name())
                        .unwrap_or_else(|| "A room that is not loaded".to_string());
                    (item, place, room)
                })
                .collect()
        }
        Err(_) => {
            signal_guard::schedule_nudge();
            Vec::new()
        }
    };

    let tab = |on: bool| {
        if on {
            "px-3 py-1.5 rounded-md text-[13px] font-semibold border border-border bg-surface text-text"
        } else {
            "px-3 py-1.5 rounded-md text-[13px] border border-transparent text-text-muted hover:text-text transition-colors"
        }
    };

    rsx! {
        div { class: "fixed inset-0 z-50 flex items-center justify-center",
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "mentions-inbox".to_string(),
                on_close: Some(on_close),
            }
            div { class: "absolute inset-0 bg-black/50", onclick: move |_| close() }
            div {
                id: "mentions-inbox",
                "data-testid": "mentions-inbox",
                role: "dialog",
                "aria-modal": "true",
                "aria-label": "Mentions and replies",
                tabindex: "-1",
                class: "relative z-10 w-full max-w-lg mx-3 max-h-[85dvh] flex flex-col bg-panel rounded-xl shadow-xl border border-border outline-none",
                div { class: "flex items-center justify-between px-5 pt-4 pb-2",
                    h1 { class: "text-[16px] font-semibold text-text", "Mentions & replies" }
                    button {
                        r#type: "button",
                        "data-testid": "mentions-inbox-close",
                        class: "p-1.5 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                        title: "Close",
                        "aria-label": "Close",
                        onclick: move |_| close(),
                        span { "aria-hidden": "true", Icon { icon: FaXmark, width: 16, height: 16 } }
                    }
                }
                div { class: "flex items-center gap-1 px-4 pb-2 border-b border-border",
                    button {
                        r#type: "button",
                        "data-testid": "mentions-tab-unread",
                        "aria-pressed": "{!show_all}",
                        class: tab(!show_all),
                        onclick: move |_| crate::util::defer(move || { crate::util::try_set(picked, Some(false)); }),
                        if unread > 0 { "Unread ({unread})" } else { "Unread" }
                    }
                    button {
                        r#type: "button",
                        "data-testid": "mentions-tab-all",
                        "aria-pressed": "{show_all}",
                        class: tab(show_all),
                        onclick: move |_| crate::util::defer(move || { crate::util::try_set(picked, Some(true)); }),
                        "All recent"
                    }
                    if unread > 0 {
                        button {
                            r#type: "button",
                            "data-testid": "mentions-mark-all-read",
                            class: "ml-auto px-2 py-1.5 rounded-md text-[13px] text-link hover:bg-surface transition-colors",
                            onclick: move |_| mark_read(|_| true),
                            "Mark all read"
                        }
                    }
                }
                if rows.is_empty() {
                    p {
                        "data-testid": "mentions-inbox-empty",
                        class: "px-5 py-10 text-center text-[13px] text-text-muted",
                        if show_all {
                            "When someone mentions you or replies to you, in any room, it shows here."
                        } else {
                            "Nothing unread. All recent keeps the ones you have read."
                        }
                    }
                } else {
                    ul { "data-testid": "mentions-list", class: "overflow-y-auto p-2 space-y-1",
                        for (item , place , room) in rows {
                            MentionRow {
                                key: "{bs58::encode(item.room).into_string()}-{item.message}",
                                item,
                                place,
                                room,
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The time today, else the date and time.
fn when_label(time_ms: i64) -> String {
    let time = crate::util::format_utc_as_local_time(time_ms);
    let at = chrono::DateTime::from_timestamp_millis(time_ms).unwrap_or_default();
    let date = local_message_date(at.timestamp_millis());
    if date == local_today() {
        time
    } else {
        format!("{}, {time}", date.format("%b %-d"))
    }
}

#[component]
fn MentionRow(item: MentionItem, place: Whereabouts, room: String) -> Element {
    let action = if item.is_reply {
        "replied to you"
    } else {
        "mentioned you"
    };
    let when = when_label(item.time_ms);
    let when_full = crate::util::format_utc_as_full_datetime(item.time_ms);
    let note = match place {
        Whereabouts::InRoom => None,
        Whereabouts::RolledOut => {
            Some("No longer in this room's history, so only this copy is left.")
        }
        Whereabouts::NoRoom => Some("This room is not loaded, so only this copy can be shown."),
    };
    let read = !item.is_unread();
    let clicked = item.clone();
    let body = rsx! {
        div { class: "flex items-baseline gap-2 text-[13px]",
            if !read {
                span {
                    "data-testid": "mention-unread-dot",
                    class: "self-center flex-shrink-0 w-2 h-2 rounded-full bg-[var(--color-link)]",
                    role: "img",
                    "aria-label": "Unread",
                }
            }
            span { class: "min-w-0 truncate",
                span { class: "font-semibold text-text", "{item.author_name}" }
                span { class: "text-text-muted", " {action} in " }
                span { class: "text-text-secondary", "{room}" }
            }
            span { class: "ml-auto flex-shrink-0 text-xs text-text-muted", title: "{when_full}", "{when}" }
        }
        div {
            class: if note.is_some() {
                "mt-0.5 text-[15px] text-text [overflow-wrap:anywhere]"
            } else {
                "mt-0.5 text-[15px] text-text [overflow-wrap:anywhere] line-clamp-3"
            },
            "{item.snippet}"
        }
    };
    rsx! {
        li {
            "data-testid": "mention-item-{item.message}",
            "data-mention-place": if note.is_some() { "gone" } else { "room" },
            if let Some(note) = note {
                // Not a jump: there is no row to go to.
                div { class: "px-3 py-2 rounded-lg",
                    {body}
                    p { "data-testid": "mention-gone-note", class: "mt-1 text-xs text-text-muted", "{note}" }
                    if !read {
                        button {
                            r#type: "button",
                            "data-testid": "mention-mark-read",
                            class: "mt-1 text-xs text-link hover:underline",
                            onclick: move |_| {
                                let item = clicked.clone();
                                mark_read(move |held| held.room == item.room && held.message == item.message)
                            },
                            "Mark read"
                        }
                    }
                }
            } else {
                button {
                    r#type: "button",
                    "data-testid": "mention-open",
                    class: "block w-full text-left px-3 py-2 rounded-lg hover:bg-surface transition-colors",
                    onclick: move |_| open_item(clicked.clone()),
                    {body}
                }
            }
        }
    }
}
