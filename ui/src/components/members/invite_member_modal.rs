use crate::components::app::{CURRENT_ROOM, ROOMS};
use crate::components::icons::{line_icon, COPY_ICON_PATH};
use crate::components::members::Invitation;
use crate::room_data::RoomData;
use dioxus::prelude::*;
use dioxus_free_icons::icons::fa_solid_icons::{FaArrowsRotate, FaQrcode, FaXmark};
use dioxus_free_icons::Icon;

/// Fallback URL for non-browser environments or when `window.location` is
/// unavailable. This is ONLY reached off the browser (native/test builds) or
/// if `web_sys::window()` returns `None` — i.e. never on a real gateway, where
/// the URL is always derived from `window.location`. It deliberately does NOT
/// embed the production contract ID: doing so baked that ID into the UI WASM,
/// and the test-publish flow then either had to corrupt the WASM to retarget it
/// (freenet/river#257) or shipped a test webapp whose invitation fallback
/// pointed at the production contract. The `CONTRACT_ID` placeholder makes the
/// non-functional fallback obvious and keeps the WASM contract-ID-agnostic.
const FALLBACK_BASE_URL: &str = "http://127.0.0.1:7509/v1/contract/web/CONTRACT_ID/";

/// Get the base URL for invitation links.
/// Derives from the current window.location so invitations work on any host/port.
/// `pub(crate)` so the `InviteViaDmPickerModal` (#252) can produce the
/// same URL shape — must match this one byte-for-byte so recipients land
/// on the right gateway.
pub(crate) fn get_invitation_base_url() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window() {
            // Get the current URL's origin (protocol + host + port) and pathname
            let location = window.location();
            let href = location.href().unwrap_or_default();
            // Remove any query string or fragment, keep the base path
            if let Some(pos) = href.find('?') {
                href[..pos].to_string()
            } else if let Some(pos) = href.find('#') {
                href[..pos].to_string()
            } else {
                href
            }
        } else {
            FALLBACK_BASE_URL.to_string()
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        FALLBACK_BASE_URL.to_string()
    }
}

/// Build the shareable invitation URL from the current app base URL and an
/// encoded invitation code.
///
/// When running from a Freenet contract path (`/v1/contract/web/<id>/` or
/// `/v2/contract/web/<id>/`), wraps the invite in `https://freenet.org/open#<id>/?invitation=<code>`
/// so recipients who have not installed Freenet yet land on a working page
/// instead of a dead `127.0.0.1` connection-refused error (and the `#...`
/// fragment stays client-side in the browser). Falls back to
/// `<base_url>?invitation=<code>` when running off a non-contract dev URL or if
/// the link would exceed `freenet.org/open`'s validated length/syntax bounds.
pub(crate) fn build_invitation_url(base_url: &str, invite_code: &str) -> String {
    if let Some(contract_id) = extract_contract_id_from_base_url(base_url) {
        let candidate = format!("https://freenet.org/open#{contract_id}/?invitation={invite_code}");
        if crate::util::share_link::parse_share_link(&candidate).is_some() {
            return candidate;
        }
    }
    format!("{base_url}?invitation={invite_code}")
}

fn extract_contract_id_from_base_url(base_url: &str) -> Option<&str> {
    let without_query = base_url.split(['?', '#']).next()?;
    for marker in ["/v1/contract/web/", "/v2/contract/web/"] {
        if let Some(pos) = without_query.find(marker) {
            let after = &without_query[pos + marker.len()..];
            let id = after.split('/').next()?;
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

async fn create_invitation(room_data: Option<RoomData>) -> Result<Invitation, String> {
    let Some(room_data) = room_data else {
        return Err("No room selected".to_string());
    };
    crate::components::members::invitation_builder::create_invitation(&room_data).await
}

#[component]
pub fn InviteMemberModal(is_active: Signal<bool>) -> Element {
    let current_room_data_signal: Memo<Option<RoomData>> = use_memo(move || {
        // freenet/river#555: anchor before the fallible ROOMS read.
        crate::util::signal_guard::anchor();
        CURRENT_ROOM
            .read()
            .owner_key
            .as_ref()
            .and_then(|key| match ROOMS.try_read() {
                Ok(rooms) => rooms.map.get(key).cloned(),
                Err(_) => {
                    crate::util::signal_guard::schedule_nudge();
                    None
                }
            })
    });

    let on_close_invite = use_callback(move |_| {
        crate::util::defer(move || {
            if let Ok(mut v) = is_active.try_write() {
                *v = false;
            }
        });
    });

    if !*is_active.read() {
        return rsx! {};
    }

    rsx! {
        // Dimmer and centring wrapper are one element, so a click outside the card hits this handler.
        // Same stacking context (.app-root) and z-index as the composer, so DOM order puts it on top.
        div {
            "data-testid": "invite-member-backdrop",
            class: "fixed inset-0 bg-black/50 z-50 flex items-center justify-center p-4",
            onclick: move |_| on_close_invite.call(()),
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "invite-member-modal".to_string(),
                on_close: Some(on_close_invite),
            }
            div {
                id: "invite-member-modal",
                "data-testid": "invite-member-modal",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "invite-member-modal-title",
                tabindex: "-1",
                class: "bg-panel rounded-xl shadow-xl max-w-lg w-full max-h-[90vh] overflow-y-auto",
                onclick: move |e| e.stop_propagation(),

                // Header
                div { class: "px-6 py-4 border-b border-border flex items-center justify-between",
                    h2 {
                        id: "invite-member-modal-title",
                        class: "text-[16px] font-semibold text-text",
                        "Invite Member"
                    }
                    button {
                        r#type: "button",
                        "data-testid": "invite-member-close-button",
                        class: "p-1 text-text-muted hover:text-text transition-colors",
                        title: "Close dialog",
                        "aria-label": "Close dialog",
                        onclick: move |_| on_close_invite.call(()),
                        span { "aria-hidden": "true", Icon { icon: FaXmark, width: 14, height: 14 } }
                    }
                }

                // Body. Mounted only while the modal is open, so every open
                // starts a fresh invitation from nothing.
                div { class: "px-6 py-4",
                    InviteMemberBody { is_active, room: current_room_data_signal }
                }
            }
        }
    }
}

#[component]
fn InviteMemberBody(is_active: Signal<bool>, room: Memo<Option<RoomData>>) -> Element {
    // A room switch closes the modal. A notification click changes CURRENT_ROOM
    // with this modal still open; re-minting for the new room would let Copy
    // Link hand out a room the user never chose, and keeping the old link would
    // leave a modal about a room that is no longer on screen.
    let opened_for = use_hook(|| CURRENT_ROOM.peek().owner_key);
    use_effect(move || {
        crate::util::signal_guard::anchor();
        let Ok(current) = CURRENT_ROOM.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return;
        };
        if current.owner_key != opened_for {
            crate::util::defer(move || {
                if let Ok(mut v) = is_active.try_write() {
                    *v = false;
                }
            });
        }
    });

    // Subscribe to the room only while it is unknown: a transient `None` retries,
    // and later room updates never re-mint the link.
    let mut invitation_future = use_resource(move || async move {
        let known = room.peek().clone();
        let room_data = if known.is_some() { known } else { room() };
        // Never mint for a room the modal was not opened for. If the room was
        // still loading and CURRENT_ROOM moved meanwhile, the effect above is
        // closing the modal; wait for that rather than race it.
        if room_data
            .as_ref()
            .is_some_and(|r| Some(r.owner_vk) != opened_for)
        {
            std::future::pending::<()>().await;
        }
        // Named from the same snapshot the link is minted from, so the message
        // can never name one room while the link grants another.
        let room_name = room_data.as_ref().map(|r| r.display_name_for_text());
        create_invitation(room_data)
            .await
            .map(|invitation| (invitation, room_name))
    });

    match &*invitation_future.read_unchecked() {
        Some(Ok((invitation, room_name))) => {
            let room_name = room_name
                .clone()
                .unwrap_or_else(|| "this chat room".to_string());

            let invite_code = invitation.to_encoded_string();
            let base_url = get_invitation_base_url();
            let invite_url = build_invitation_url(&base_url, &invite_code);

            let default_msg = format!(
                "You've been invited to join the chat room \"{}\"!\n\n\
                To join:\n\
                1. Install Freenet from https://freenet.org\n\
                2. Open this link:\n\
                {}\n\n\
                IMPORTANT: This invitation is for you only — do not share it with anyone else. \
                It contains a unique identity key. If someone else uses this link, you will both \
                share the same identity and neither will work correctly.",
                room_name, invite_url
            );

            rsx! {
                // Recommended path first: ask, then send the
                // invitation as a DM via the built-in
                // "Share invite" flow (#252, #457). It hands
                // the recipient a one-click Accept card and
                // never puts a bearer credential through an
                // outside channel, so it belongs ABOVE the
                // link/code it is meant to displace.
                div {
                    "data-testid": "invite-dm-recommendation",
                    class: "mb-4 p-3 bg-surface border-l-2 border-[var(--color-link)] rounded-r-lg",
                    p { class: "text-[15px] text-text",
                        span { class: "font-medium", "Best way to invite someone: send the invitation in a DM. " }
                        "Ask whether they'd like to join first. Then, in any room you already share with them, click their name in the member list, choose "
                        span { class: "font-medium", "Share invite" }
                        ", and pick this room. River drops an invitation card into your DM thread that they accept in one click — nothing to copy, paste, or leak."
                    }
                }

                // Fallback path (no shared room yet): the
                // link/code below are bearer credentials — a
                // single reusable identity — hence the
                // one-person-only warning.
                div {
                    "data-testid": "invite-share-warning",
                    class: "mb-4 p-3 bg-surface border-l-2 border-[var(--color-warning-text)] rounded-r-lg",
                    p { class: "text-[15px] text-text",
                        span { class: "font-medium", "No DM yet? Share the link or code below privately, with one person only. " }
                        "Each invitation creates a unique identity and is good for exactly one person. If two people use the same link or code, they share one identity and neither works correctly. Click "
                        span { class: "font-medium", "New Invitation" }
                        " for every additional person."
                    }
                }

                InvitationContent {
                    invitation_text: default_msg,
                    invitation_url: invite_url,
                    invitation_code: invite_code,
                    is_active,
                    // Clear first, so the old link can't be copied while the new one is signed.
                    on_new_invitation: move |_| {
                        invitation_future.clear();
                        invitation_future.restart();
                    }
                }
            }
        }
        // Not an error to retry: a newcomer cannot invite until sponsored.
        Some(Err(err))
            if err.as_str()
                == crate::components::members::invitation_builder::NEWCOMER_CANNOT_INVITE =>
        {
            rsx! {
                div { class: "text-center py-8",
                    p {
                        "data-testid": "invite-member-newcomer",
                        class: "text-text mb-4",
                        "{err}"
                    }
                    button {
                        class: "px-4 py-2 bg-surface hover:bg-surface-hover text-text rounded-lg transition-colors",
                        onclick: move |_| {
                            crate::util::defer(move || {
                                if let Ok(mut v) = is_active.try_write() {
                                    *v = false;
                                }
                            });
                        },
                        "Close"
                    }
                }
            }
        }
        Some(Err(err)) => {
            rsx! {
                div { class: "text-center py-8",
                    p { class: "text-danger mb-4", "{err}" }
                    button {
                        class: "px-4 py-2 bg-surface hover:bg-surface-hover text-text rounded-lg transition-colors",
                        onclick: move |_| {
                            invitation_future.clear();
                            invitation_future.restart();
                        },
                        "Try Again"
                    }
                }
            }
        }
        None => {
            rsx! {
                div { class: "text-center py-8",
                    div { class: "w-8 h-8 border-2 border-accent border-t-transparent rounded-full animate-spin mx-auto mb-4" }
                    p { class: "text-text-muted", "Generating invitation" }
                }
            }
        }
    }
}

#[component]
fn InvitationContent(
    invitation_text: String,
    invitation_url: String,
    invitation_code: String,
    is_active: Signal<bool>,
    on_new_invitation: EventHandler<()>,
) -> Element {
    let mut copy_msg_text = use_signal(|| "Copy Message".to_string());
    let mut copy_link_text = use_signal(|| "Copy Link".to_string());
    let mut copy_code_text = use_signal(|| "Copy Code".to_string());

    // Clone the texts for use in the closures
    let invitation_text_for_clipboard = invitation_text.clone();
    let invitation_url_for_clipboard = invitation_url.clone();
    let invitation_code_for_clipboard = invitation_code.clone();
    let qr_markup = crate::invite_qr::invitation_qr_svg(&invitation_code);

    let copy_message_to_clipboard = move |_| {
        crate::util::copy_to_clipboard(&invitation_text_for_clipboard);
        copy_msg_text.set("Copied!".to_string());
        copy_link_text.set("Copy Link".to_string());
        copy_code_text.set("Copy Code".to_string());
    };

    let copy_link_to_clipboard = {
        move |_| {
            crate::util::copy_to_clipboard(&invitation_url_for_clipboard);
            copy_link_text.set("Copied!".to_string());
            copy_msg_text.set("Copy Message".to_string());
            copy_code_text.set("Copy Code".to_string());
        }
    };

    let copy_code_to_clipboard = {
        move |_| {
            crate::util::copy_to_clipboard(&invitation_code_for_clipboard);
            copy_code_text.set("Copied!".to_string());
            copy_link_text.set("Copy Link".to_string());
            copy_msg_text.set("Copy Message".to_string());
        }
    };

    rsx! {
        // Link section
        div { class: "mb-4",
            label {
                r#for: "invite-link-input",
                class: "block text-sm font-medium text-text mb-1",
                "Invitation link:"
            }
            div { class: "flex gap-2",
                input {
                    id: "invite-link-input",
                    "data-testid": "invite-link-input",
                    class: "flex-1 px-3 py-2 bg-surface border border-border rounded-xl text-[15px] text-text font-mono truncate",
                    r#type: "text",
                    value: invitation_url,
                    readonly: true
                }
                button {
                    "data-testid": "invite-copy-link-button",
                    class: "px-3 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] rounded-lg transition-colors flex items-center gap-2",
                    onclick: copy_link_to_clipboard,
                    {line_icon(COPY_ICON_PATH, 15)}
                    span { "{copy_link_text}" }
                }
            }
        }

        // Portable invite-code section. Useful when the recipient wants to
        // paste directly into River's "Enter Invite Code" box on any host/peer
        // (including self-hosted gateways or non-default ports, freenet/river#381).
        // It is the exact same bearer credential the link carries in its
        // `?invitation=` parameter, so it is no more sensitive to share than
        // the link, and the same "share privately with one person" warning
        // above applies.
        div { class: "mb-4",
            label {
                r#for: "invite-code-input",
                class: "block text-sm font-medium text-text mb-1",
                "Portable invite code:"
            }
            p { class: "text-[13px] text-text-muted mb-1",
                "Works on any host or peer. The recipient pastes this into River's \u{201c}Enter Invite Code\u{201d} box."
            }
            div { class: "flex gap-2",
                input {
                    id: "invite-code-input",
                    "data-testid": "invite-code-input",
                    class: "flex-1 px-3 py-2 bg-surface border border-border rounded-xl text-[15px] text-text font-mono truncate",
                    r#type: "text",
                    value: invitation_code,
                    readonly: true
                }
                button {
                    "data-testid": "invite-copy-code-button",
                    class: "px-3 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] rounded-lg transition-colors flex items-center gap-2",
                    onclick: copy_code_to_clipboard,
                    {line_icon(COPY_ICON_PATH, 15)}
                    span { "{copy_code_text}" }
                }
            }
        }

        // Same bearer credential as the code above, drawn so two people in
        // the same place can pass it without another app (freenet/river#741).
        // The QR encodes the compact portable code directly so scanning works
        // in-app without going through an external page.
        div {
            "data-testid": "invite-qr",
            class: "mb-4",
            div { class: "flex items-center gap-2 mb-1",
                Icon { icon: FaQrcode, width: 14, height: 14 }
                span { class: "text-sm font-medium text-text", "QR code" }
            }
            p { class: "text-[13px] text-text-muted mb-2",
                "Have the other person open Enter Invite Code and tap Scan QR code. This is the same single-use code as above."
            }
            match qr_markup {
                Ok(svg) => rsx! {
                    div {
                        class: "bg-white rounded-lg p-3",
                        dangerous_inner_html: "{svg}",
                    }
                },
                Err(err) => rsx! {
                    p {
                        "data-testid": "invite-qr-error",
                        class: "text-sm text-danger",
                        "{err}"
                    }
                },
            }
        }

        // Full message section
        div { class: "mb-4",
            div { class: "block text-sm font-medium text-text mb-1", "Full invitation message:" }
            div {
                "data-testid": "invite-message-text",
                class: "p-3 bg-surface rounded-lg text-xs text-text font-mono whitespace-pre-wrap max-h-40 overflow-y-auto",
                "{invitation_text}"
            }
        }

        // Action buttons
        div { class: "flex flex-wrap gap-2",
            button {
                "data-testid": "invite-copy-message-button",
                class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] font-medium rounded-lg transition-colors flex items-center gap-2",
                onclick: copy_message_to_clipboard,
                {line_icon(COPY_ICON_PATH, 15)}
                span { "{copy_msg_text}" }
            }
            button {
                "data-testid": "invite-new-invitation-button",
                class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] rounded-lg transition-colors flex items-center gap-2",
                onclick: move |_| {
                    copy_msg_text.set("Copy Message".to_string());
                    copy_link_text.set("Copy Link".to_string());
                    copy_code_text.set("Copy Code".to_string());
                    on_new_invitation.call(());
                },
                Icon { icon: FaArrowsRotate, width: 14, height: 14 }
                span { "New Invitation" }
            }
            button {
                "data-testid": "invite-member-close-footer-button",
                class: "px-4 py-2 text-text-muted hover:text-text text-[15px] rounded-lg transition-colors",
                onclick: move |_| {
                    crate::util::defer(move || {
                        if let Ok(mut v) = is_active.try_write() {
                            *v = false;
                        }
                    });
                },
                "Close"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_invitation_url, create_invitation};
    use futures::executor::block_on;

    // Refused before signing (which reads the `WEB_API` global), so no Dioxus runtime is needed.
    #[test]
    fn a_room_without_a_local_key_is_refused_before_signing() {
        let owner = ed25519_dalek::SigningKey::from_bytes(&[3; 32]).verifying_key();
        let mut room = crate::room_data::test_minimal_room_data(owner);
        room.self_sk = None;
        let refused = block_on(create_invitation(Some(room))).err();
        assert!(
            refused
                .as_deref()
                .is_some_and(|e| e.contains("local signing key for this room is unavailable")),
            "got {refused:?}"
        );
    }

    #[test]
    fn contract_url_produces_freenet_org_open_invite_link() {
        let contract_id = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
        let base = format!("http://127.0.0.1:7509/v1/contract/web/{contract_id}/");
        assert_eq!(
            build_invitation_url(&base, "abc123"),
            format!("https://freenet.org/open#{contract_id}/?invitation=abc123")
        );

        let v2_base = format!("https://try.freenet.org/v2/contract/web/{contract_id}/");
        assert_eq!(
            build_invitation_url(&v2_base, "abc123"),
            format!("https://freenet.org/open#{contract_id}/?invitation=abc123")
        );
    }

    #[test]
    fn non_contract_or_oversized_invite_falls_back_to_direct_base_url() {
        assert_eq!(
            build_invitation_url("http://127.0.0.1:8080/", "abc123"),
            "http://127.0.0.1:8080/?invitation=abc123"
        );
        assert_eq!(
            build_invitation_url(
                "http://127.0.0.1:7509/v1/contract/web/CONTRACT_ID/",
                "abc123"
            ),
            "http://127.0.0.1:7509/v1/contract/web/CONTRACT_ID/?invitation=abc123"
        );
        let contract_id = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
        let base = format!("http://127.0.0.1:7509/v1/contract/web/{contract_id}/");
        // Exact 2000-byte rest boundary (`/?invitation=` is 13 bytes).
        let fits_code = "a".repeat(1987);
        assert_eq!(
            build_invitation_url(&base, &fits_code),
            format!("https://freenet.org/open#{contract_id}/?invitation={fits_code}")
        );
        let too_long_code = "a".repeat(1988);
        assert_eq!(
            build_invitation_url(&base, &too_long_code),
            format!("{base}?invitation={too_long_code}")
        );
        let all_ones = format!("http://127.0.0.1:7509/v1/contract/web/{}/", "1".repeat(32));
        assert_eq!(
            build_invitation_url(&all_ones, "abc123"),
            format!("{all_ones}?invitation=abc123")
        );
        let no_slash = format!("http://127.0.0.1:7509/v1/contract/web/{contract_id}");
        assert_eq!(
            build_invitation_url(&no_slash, "abc123"),
            format!("https://freenet.org/open#{contract_id}/?invitation=abc123")
        );
    }
}
