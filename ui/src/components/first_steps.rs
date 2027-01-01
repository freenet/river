//! The ways in offered to someone with no room open: River Lobby, which
//! anyone can write in at once, then the public rooms, an invitation to
//! Freenet Official, a room of their own, or an invite code they were given.
//! The words are shared with the native app in [`river_discover::start`].

use crate::components::app::moved_dms::website_host;
use crate::components::app::{MobileView, CREATE_ROOM_MODAL, MOBILE_VIEW};
use crate::components::user_wait_dots::LocalModals;
use dioxus::prelude::*;
use river_discover::start::{
    BROWSE_BUTTON, CODE_LINK, CREATE_LINK, INVITE_FORM_URL, LOBBY_BUTTON, LOBBY_NOTE,
    LOBBY_OWNER_KEY, OFFICIAL_LINK,
};
use std::cell::Cell;
use std::rc::Rc;

/// Where an invitation to Freenet Official is given out. A visitor to River on
/// the website goes to the page that brings them back to the same hostname,
/// which is where their browser keeps their identity.
pub(crate) fn official_invite_href() -> String {
    invite_href_for(website_host())
}

fn invite_href_for(host: Option<&str>) -> String {
    match host {
        Some(host) => format!("https://freenet.org/try/?host={host}"),
        None => INVITE_FORM_URL.to_string(),
    }
}

/// Open River Lobby as a Discover card does: read it, and the first message
/// joins. Someone already in it gets their own room.
fn open_lobby() {
    crate::util::defer(|| {
        crate::public_room::open_from_discover(LOBBY_OWNER_KEY);
        *MOBILE_VIEW.write() = MobileView::Chat;
    });
}

/// The two buttons: a room to talk in now, and the list of the others.
#[component]
pub(crate) fn StartButtons() -> Element {
    rsx! {
        div { class: "mt-6 w-full max-w-sm flex flex-col gap-3",
            button {
                r#type: "button",
                "data-testid": "welcome-lobby-button",
                class: "w-full px-4 py-2.5 rounded-lg bg-accent text-white hover:opacity-90 transition-opacity",
                onclick: move |_| open_lobby(),
                span { class: "block text-base font-semibold", "{LOBBY_BUTTON}" }
                span { class: "block text-xs", "{LOBBY_NOTE}" }
            }
            button {
                r#type: "button",
                "data-testid": "welcome-browse-button",
                class: "w-full px-4 py-2.5 rounded-lg bg-surface hover:bg-surface-hover border border-border text-base text-text transition-colors",
                onclick: move |_| crate::components::discover::open_discover(),
                "{BROWSE_BUTTON}"
            }
        }
    }
}

/// The invitation to Freenet Official, as a link that leaves River.
#[component]
pub(crate) fn OfficialInviteLink() -> Element {
    rsx! {
        p { class: "text-sm text-text-muted mt-4",
            a {
                class: "text-accent hover:underline",
                "data-testid": "welcome-official-link",
                href: official_invite_href(),
                target: "_blank",
                rel: "noopener noreferrer",
                "{OFFICIAL_LINK}"
            }
        }
    }
}

/// The quiet ones: a room of their own, or a code they already have.
#[component]
pub(crate) fn OwnRoomOrCode() -> Element {
    let local_modals = use_context::<LocalModals>();
    let mut join_with_code = local_modals.join_with_code;
    // The dialog was opened from here, so closing it comes back here.
    let from_here = use_hook(|| Rc::new(Cell::new(false)));
    let opened = from_here.clone();
    use_effect(move || {
        crate::util::signal_guard::anchor();
        let Ok(open) = join_with_code.try_read().map(|v| *v) else {
            crate::util::signal_guard::schedule_nudge();
            return;
        };
        if !open && from_here.replace(false) {
            crate::util::defer(|| *MOBILE_VIEW.write() = MobileView::Chat);
        }
    });
    const LINK: &str = "px-2 min-h-10 rounded-md hover:text-text hover:underline transition-colors";
    rsx! {
        div { class: "mt-1 flex flex-wrap items-center justify-center text-xs text-text-muted",
            button {
                r#type: "button",
                "data-testid": "welcome-create-button",
                class: LINK,
                onclick: move |_| {
                    crate::util::defer(|| {
                        CREATE_ROOM_MODAL.write().show = true;
                    });
                },
                "{CREATE_LINK}"
            }
            span { "aria-hidden": "true", "\u{b7}" }
            button {
                r#type: "button",
                "data-testid": "welcome-code-button",
                class: LINK,
                onclick: move |_| {
                    let opened = opened.clone();
                    crate::util::defer(move || {
                        // The dialog lives in the room list, which a phone hides
                        // behind the conversation.
                        *MOBILE_VIEW.write() = MobileView::Rooms;
                        if let Ok(mut open) = join_with_code.try_write() {
                            *open = true;
                            opened.set(true);
                        }
                    });
                },
                "{CODE_LINK}"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_website_visitor_is_brought_back_to_the_hostname_they_came_from() {
        assert_eq!(
            invite_href_for(Some("web.freenet.org")),
            "https://freenet.org/try/?host=web.freenet.org"
        );
        assert_eq!(invite_href_for(None), INVITE_FORM_URL);
    }

    #[test]
    fn the_lobby_button_opens_a_full_room_key() {
        assert!(crate::public_room::parse_room_param(LOBBY_OWNER_KEY).is_ok());
        assert_ne!(
            LOBBY_OWNER_KEY,
            crate::short_handle::OFFICIAL_ROOM_OWNER_KEY
        );
    }
}
