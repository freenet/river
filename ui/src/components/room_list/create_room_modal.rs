use crate::components::app::{CREATE_ROOM_MODAL, CURRENT_ROOM, ROOMS};
use crate::util::display_name::{contains_hidden_chars, EMOJI_REJECTION_MESSAGE};
use dioxus::prelude::*;
use ed25519_dalek::SigningKey;

#[component]
pub fn CreateRoomModal() -> Element {
    let mut room_name = use_signal(String::new);
    let mut nickname = use_signal(String::new);
    let mut is_private = use_signal(|| false);
    let mut anyone_can_join = use_signal(|| false);
    let mut list_in_discover = use_signal(|| false);
    // Asked once, with the warning, before a room that anyone can join is created.
    let mut confirming_open = use_signal(|| false);
    // From the first accepted click until the room is made, so a double click
    // makes one room. The guard is read and set synchronously (two clicks can
    // arrive before anything re-renders); the signal only disables the buttons
    // and is written deferred.
    let creating_guard = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(false)));
    let mut creating = use_signal(|| false);
    let guard = creating_guard.clone();
    let create_room = use_callback(move |_: ()| {
        use dioxus::logger::tracing::info;
        info!("🔵 Create room button clicked");

        let name = room_name.read().clone();
        if name.is_empty() {
            info!("🔴 Room name is empty, returning");
            return;
        }
        if contains_hidden_chars(&nickname.read()) {
            info!("🔴 {EMOJI_REJECTION_MESSAGE} — room creation blocked");
            return;
        }
        // The room's first configuration and the creator's nickname must
        // pass the checks the room applies (shown under the fields below).
        if let Some(reason) = new_room_limit_refusal(&name, &nickname.read()) {
            info!("🔴 {reason} — room creation blocked");
            return;
        }
        if guard.get() {
            info!("🔴 Already creating a room, ignoring");
            return;
        }
        guard.set(true);
        crate::util::defer(move || creating.set(true));
        info!("🔵 Room name: {}", name);

        // Generate key outside the borrow
        info!("🔵 Generating signing key...");
        let self_sk = SigningKey::generate(&mut rand::thread_rng());
        // Keep a clone of the signing key for delegate storage (self_sk is moved into room creation)
        let sk_clone = self_sk.clone();
        let nick = nickname.read().clone();
        let private = *is_private.read();
        // Inert in a private room, so never carried into one.
        let open_admission = *anyone_can_join.read() && !private;
        let listed = *list_in_discover.read() && open_admission;
        info!(
            "🔵 Creating {} room with nickname: {}",
            if private { "private" } else { "public" },
            nick
        );

        let reset_guard = guard.clone();
        // Defer all signal mutations to a clean execution context to
        // prevent RefCell re-entrant borrow panics.
        crate::util::defer(move || {
            // Create room and get the key
            info!("🔵 About to call create_new_room_with_name...");
            let new_room_key = ROOMS.with_mut(|rooms| {
                rooms.create_new_room_with_discover(
                    self_sk,
                    name,
                    nick,
                    private,
                    open_admission,
                    listed,
                )
            });
            info!("🔵 Room created with key: {:?}", new_room_key);

            // Snapshot data needed for subscription dispatch BEFORE entering
            // the async block. We fire EnsureRoomSubscription only for rooms
            // we own (the creator is by definition the owner here, so the
            // condition is always true on this path; we still gate on it for
            // clarity and so future "create-on-behalf-of" code paths don't
            // accidentally subscribe to a room they don't own).
            let contract_id_bytes: [u8; 32] = ROOMS.with(|rooms| {
                rooms
                    .map
                    .get(&new_room_key)
                    .map(|rd| **rd.contract_key.id())
                    .unwrap_or([0u8; 32])
            });

            // Store signing key in delegate so it can sign messages on behalf of this room
            let room_key_bytes = new_room_key.to_bytes();
            crate::util::safe_spawn_local(async move {
                use crate::signing::store_signing_key;
                use dioxus::logger::tracing::{error, info, warn};
                info!("Storing signing key in delegate for new room");

                // Order matters: StoreSigningKey first, await response,
                // then EnsureRoomSubscription. The delegate's
                // EnsureRoomSubscription handler probes for the signing
                // key and refuses to subscribe if it isn't on file
                // (#228 PR 2 v2 Fix 5). Sending them out of order would
                // produce a spurious "no signing key on file" error.
                if let Err(e) = store_signing_key(room_key_bytes, &sk_clone).await {
                    error!("Failed to store signing key in delegate: {}", e);
                    return;
                }
                info!("Signing key stored in delegate for new room");

                // Owner-mode room: ask the delegate to subscribe so it
                // drives async secret rotation when membership changes
                // (auto-prune, etc.). Idempotent across the session.
                match crate::components::app::chat_delegate::ensure_room_subscription_once(
                    room_key_bytes,
                    contract_id_bytes,
                )
                .await
                {
                    Ok(true) => info!("Delegate subscribed to newly-created room"),
                    Ok(false) => {
                        info!("EnsureRoomSubscription was a no-op (already sent this session)")
                    }
                    Err(e) => warn!("Failed to fire EnsureRoomSubscription for new room: {}", e),
                }
            });

            // Update current room
            info!("🔵 Updating CURRENT_ROOM...");
            crate::public_room::close();
            CURRENT_ROOM.with_mut(|current_room| {
                current_room.owner_key = Some(new_room_key);
            });
            info!("🔵 CURRENT_ROOM updated");

            // Mark room as needing sync (this will trigger use_effect in app.rs)
            info!("🔵 Marking room for synchronization...");
            crate::components::app::mark_needs_sync(new_room_key);
            info!("🔵 Room marked for sync");

            // Reset and close modal
            info!("🔵 Resetting form fields...");
            room_name.set(String::new());
            nickname.set(String::new());
            is_private.set(false);
            anyone_can_join.set(false);
            list_in_discover.set(false);
            confirming_open.set(false);
            reset_guard.set(false);
            creating.set(false);
            info!("🔵 Closing modal...");
            CREATE_ROOM_MODAL.with_mut(|modal| {
                modal.show = false;
            });
            info!("🔵 Modal closed");
            info!("🔵 Create room handler completed successfully");
        });
    });

    // Create, or first ask about an open room.
    let mut submit = move |_| {
        let open =
            crate::util::open_admission::OPEN_ACTIONS_ENABLED && anyone_can_join() && !is_private();
        if open && !room_name.read().is_empty() {
            crate::util::defer(move || confirming_open.set(true));
        } else {
            create_room.call(());
        }
    };
    // Closing the dialog drops the open-room choice with it.
    let close_modal = move || {
        crate::util::defer(move || {
            anyone_can_join.set(false);
            list_in_discover.set(false);
            confirming_open.set(false);
            CREATE_ROOM_MODAL.with_mut(|modal| {
                modal.show = false;
            });
        });
    };

    let on_close_create_room = use_callback(move |_| close_modal());

    let is_open = CREATE_ROOM_MODAL.read().show;

    if !is_open {
        return rsx! {};
    }

    // Input-time rejection (UX, not the security boundary — see
    // `crate::util::display_name`). Emoji would be stripped at render time
    // anyway; telling the user up front beats silently losing characters.
    let nickname_has_emoji = contains_hidden_chars(&nickname());
    let limit_refusal = new_room_limit_refusal(&room_name(), &nickname());
    let limit_blocked = limit_refusal.is_some();

    rsx! {
        // Dimmer and centring wrapper are one element, so a click outside the card hits this handler.
        div {
            class: "fixed inset-0 bg-black/50 z-50 flex items-center justify-center p-4",
            // Signal mutation from an event handler must be deferred
            // (dioxus-signal-safety: direct writes here are the Firefox
            // mobile RefCell re-entrancy crash path).
            onclick: move |_| close_modal(),
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "create-room-modal".to_string(),
                on_close: Some(on_close_create_room),
            }
            div {
                id: "create-room-modal",
                "data-testid": "create-room-modal",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "create-room-modal-title",
                tabindex: "-1",
                class: "bg-panel rounded-xl shadow-xl max-w-md w-full",
                onclick: move |e| e.stop_propagation(),

                // Header
                div { class: "px-6 py-4 border-b border-border",
                    h2 {
                        id: "create-room-modal-title",
                        class: "text-[16px] font-semibold text-text",
                        "Create New Room"
                    }
                }

                // Body
                div { class: "px-6 py-4 space-y-4",
                    div {
                        label {
                            r#for: "create-room-name-input",
                            class: "block text-sm font-medium text-text mb-1",
                            "Room Name"
                        }
                        input {
                            id: "create-room-name-input",
                            "data-testid": "create-room-name-input",
                            class: "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text placeholder-text-muted focus:outline-none focus:border-text-muted",
                            value: "{room_name}",
                            placeholder: "Enter room name",
                            // `oninput` tracks the live value so a re-render
                            // cannot re-write this volatile `value` attribute
                            // with stale text (freenet/river#564). Defensive
                            // here rather than a reproduced bug: this modal does
                            // re-render (it reads CREATE_ROOM_MODAL, and the
                            // private-room checkbox re-renders it), but every
                            // route to that blurs this input first, firing
                            // `onchange` before the render. `oninput` removes
                            // the field from the class regardless.
                            //
                            // `onchange` is KEPT alongside it: dropping it would
                            // lose the value from anything that sets `.value`
                            // and fires only `change` (some password managers,
                            // and synthetic events), and the failure is silent,
                            // since `create_room` returns on an empty name with
                            // only a log line.
                            oninput: move |evt| room_name.set(evt.value().to_string()),
                            onchange: move |evt| room_name.set(evt.value().to_string())
                        }
                    }

                    div {
                        label {
                            r#for: "create-room-nickname-input",
                            class: "block text-sm font-medium text-text mb-1",
                            "Your Nickname"
                        }
                        input {
                            id: "create-room-nickname-input",
                            "data-testid": "create-room-nickname-input",
                            class: if nickname_has_emoji {
                                "w-full px-3 py-2 bg-surface border border-danger rounded-lg text-text placeholder-text-muted focus:outline-none focus:ring-2 focus:ring-danger focus:border-danger"
                            } else {
                                "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text placeholder-text-muted focus:outline-none focus:border-text-muted"
                            },
                            "aria-invalid": if nickname_has_emoji { "true" } else { "false" },
                            value: "{nickname}",
                            placeholder: "Enter your nickname",
                            // Both handlers, for the same reason as the room
                            // name above: an empty nickname is accepted
                            // silently, so a `change`-only writer must not be
                            // able to drop the value.
                            oninput: move |evt| nickname.set(evt.value().to_string()),
                            onchange: move |evt| nickname.set(evt.value().to_string())
                        }
                        if nickname_has_emoji {
                            p {
                                "data-testid": "create-room-nickname-emoji-error",
                                class: "mt-1 text-xs text-danger",
                                role: "alert",
                                "{EMOJI_REJECTION_MESSAGE}"
                            }
                        }
                        if let Some(reason) = limit_refusal {
                            p {
                                "data-testid": "create-room-limit-error",
                                class: "mt-1 text-xs text-danger",
                                role: "alert",
                                "{reason}"
                            }
                        }
                    }

                    label { class: "flex items-center gap-3 cursor-pointer",
                        input {
                            "data-testid": "create-room-private-checkbox",
                            r#type: "checkbox",
                            class: "w-4 h-4 rounded border-border text-accent focus:ring-accent/50",
                            checked: "{is_private}",
                            onchange: move |evt| {
                                let private = evt.value() == "true";
                                crate::util::defer(move || {
                                    is_private.set(private);
                                    if private {
                                        anyone_can_join.set(false);
                                        list_in_discover.set(false);
                                        confirming_open.set(false);
                                    }
                                });
                            }
                        }
                        span { class: "text-[15px] text-text",
                            "Private room (messages will be encrypted)"
                        }
                    }

                    // The policy is inert in a private room, so the control is not offered there.
                    if !is_private() && crate::util::open_admission::show_create_control(crate::util::open_admission::OPEN_ACTIONS_ENABLED) {
                        label { class: "flex items-center gap-3 cursor-pointer",
                            input {
                                "data-testid": "create-room-anyone-can-join-checkbox",
                                r#type: "checkbox",
                                class: "w-4 h-4 rounded border-border text-accent focus:ring-accent/50",
                                checked: "{anyone_can_join}",
                                onchange: move |evt| {
                                    let on = evt.value() == "true";
                                    crate::util::defer(move || {
                                        anyone_can_join.set(on);
                                        if !on {
                                            list_in_discover.set(false);
                                            confirming_open.set(false);
                                        }
                                    });
                                }
                            }
                            span { class: "text-[15px] text-text",
                                "Anyone can join (needs moderation)"
                            }
                        }
                        if anyone_can_join() {
                            p {
                                "data-testid": "create-room-anyone-can-join-warning",
                                class: "text-xs text-text-muted",
                                "{crate::util::open_admission::ANYONE_CAN_JOIN_WARNING}"
                            }
                        }
                        if anyone_can_join() {
                            label { class: "flex items-center gap-3 cursor-pointer pl-6",
                                input {
                                    "data-testid": "create-room-list-in-discover-checkbox",
                                    r#type: "checkbox",
                                    class: "w-4 h-4 rounded border-border text-accent focus:ring-accent/50",
                                    checked: "{list_in_discover}",
                                    onchange: move |evt| {
                                        let on = evt.value() == "true";
                                        crate::util::defer(move || {
                                            list_in_discover.set(on);
                                        });
                                    }
                                }
                                span { class: "text-[15px] text-text",
                                    "List in Discover"
                                }
                            }
                            p {
                                "data-testid": "create-room-list-in-discover-note",
                                class: "text-xs text-text-muted pl-6",
                                "{crate::util::open_admission::LIST_IN_DISCOVER_NOTE}"
                            }
                        }
                    }
                }

                if confirming_open() && anyone_can_join() {
                    div {
                        "data-testid": "create-room-anyone-can-join-confirm",
                        class: "mx-6 mb-4 p-3 bg-surface border border-border rounded-xl",
                        p { class: "text-sm text-text mb-2",
                            "{crate::util::open_admission::TURN_ON_CONFIRMATION}"
                        }
                        div { class: "flex gap-2",
                            button {
                                "data-testid": "create-room-anyone-can-join-confirm-button",
                                class: "px-3 py-1.5 rounded-lg text-sm font-semibold bg-danger text-white",
                                // The same gates as the footer button: a name that is
                                // refused, or one being made, cannot be confirmed.
                                disabled: nickname_has_emoji
                                    || limit_blocked
                                    || room_name().is_empty()
                                    || creating(),
                                onclick: move |_| create_room.call(()),
                                "Create room anyone can join"
                            }
                            button {
                                "data-testid": "create-room-anyone-can-join-back-button",
                                class: "px-3 py-1.5 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface-hover",
                                onclick: move |_| {
                                    crate::util::defer(move || confirming_open.set(false));
                                },
                                "Back"
                            }
                        }
                    }
                }

                // Footer
                div { class: "px-6 py-4 border-t border-border flex justify-end gap-3",
                    button {
                        "data-testid": "create-room-cancel-button",
                        class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                        // Deferred close — same signal-safety rule as the
                        // backdrop handler above.
                        onclick: move |_| close_modal(),
                        "Cancel"
                    }
                    button {
                        "data-testid": "create-room-submit-button",
                        class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] font-medium rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                        // Disabled rather than silently no-op, matching the
                        // accept-invitation modal's nickname gate.
                        disabled: nickname_has_emoji || limit_blocked || creating(),
                        onclick: submit,
                        "Create Room"
                    }
                }
            }
        }
    }
}

/// Why a room named `name`, created by someone nicknamed `nickname`, would
/// not be taken as entered (a name or nickname over the new room's default
/// limits), if it would not. The owner id does not affect the answer, so a
/// fixed key stands in for the one generated at creation.
fn new_room_limit_refusal(name: &str, nickname: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let params = river_core::room_state::ChatRoomParametersV1 {
        owner: SigningKey::from_bytes(&[1u8; 32]).verifying_key(),
    };
    river_core::room_state::configuration::new_room_refusal(&params, name, nickname)
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    /// A name or nickname over the new room's default limits is refused
    /// with a reason; an empty name is left to the existing empty check.
    #[test]
    fn a_new_room_over_the_default_limits_is_refused() {
        assert_eq!(new_room_limit_refusal("Room", "Alex"), None);
        assert_eq!(new_room_limit_refusal("", "Alex"), None);
        assert!(new_room_limit_refusal(&"n".repeat(101), "Alex").is_some());
        assert!(new_room_limit_refusal("Room", &"k".repeat(51)).is_some());
    }
}
