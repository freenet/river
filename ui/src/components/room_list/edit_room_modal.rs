use super::room_name_field::RoomNameField;
use crate::components::app::chat_delegate::save_rooms_to_delegate;
use crate::components::app::{CURRENT_ROOM, EDIT_ROOM_MODAL, ROOMS};
use crate::room_data::RoomData;
use crate::util::ecies::{seal_for_room, unseal_text_or_placeholder};
use dioxus::logger::tracing::{error, info, warn};
use dioxus::prelude::*;
use dioxus_free_icons::icons::fa_solid_icons::FaCopy;
use dioxus_free_icons::Icon;
use ed25519_dalek::VerifyingKey;
use freenet_scaffold::ComposableState;
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::privacy::PrivacyMode;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1Delta};
use std::ops::Deref;
use wasm_bindgen_futures::spawn_local;

/// The two owner gates this modal applies, decided together.
///
/// They are bundled in one struct, and produced by one function, so they cannot
/// drift apart: the whole point of review finding R4 is that they are NOT the
/// same question. `is_owner` is a property of the PUBLIC key and drives only the
/// *informational* surfaces (the leave warning, whether the owner-only secret
/// row exists at all). `can_edit` additionally requires the PRIVATE half and
/// drives every *editing* affordance — gating an editable control on `is_owner`
/// alone offers a key-less owner a control whose save then bails with only a log
/// line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct OwnerEditGate {
    is_owner: bool,
    can_edit: bool,
}

impl OwnerEditGate {
    /// Neither owner nor editor: the read-only answer for an unknown room or an
    /// unknown local identity.
    const DENIED: Self = Self {
        is_owner: false,
        can_edit: false,
    };

    /// Decide both gates for `room_data` viewed as the room owned by `room_vk`.
    fn for_room(room_data: &RoomData, room_vk: &VerifyingKey) -> Self {
        // Public half only: ownership IS a property of the public key, and an
        // unknown local identity is not the owner (which renders the modal
        // read-only).
        let is_owner = room_data.self_verifying_key() == Some(*room_vk);
        Self {
            is_owner,
            // Every configuration change is signed, so PERFORMING one needs the
            // private half as well as ownership. Identical to `is_owner`
            // whenever the key is held, which is every room written by a
            // shipped River today.
            can_edit: is_owner && room_data.signing_key().is_some(),
        }
    }
}

#[component]
pub fn EditRoomModal() -> Element {
    // State for leave confirmation
    let mut show_leave_confirmation = use_signal(|| false);

    // Memoize the room being edited
    let editing_room = use_memo(move || {
        // freenet/river#555: anchor before the fallible ROOMS read so a contended
        // pass cannot leave this modal (mounted for the whole session) stale.
        crate::util::signal_guard::anchor();
        EDIT_ROOM_MODAL.read().room.and_then(|editing_room_vk| {
            let rooms = match ROOMS.try_read() {
                Ok(rooms) => rooms,
                Err(_) => {
                    crate::util::signal_guard::schedule_nudge();
                    return None;
                }
            };
            rooms.map.iter().find_map(|(room_vk, room_data)| {
                if &editing_room_vk == room_vk {
                    Some(room_data.clone())
                } else {
                    None
                }
            })
        })
    });

    // Memoize the room configuration
    let room_config = use_memo(move || {
        editing_room
            .read()
            .as_ref()
            .map(|room_data| room_data.room_state.configuration.configuration.clone())
    });

    // Memoize both owner gates for the room being edited. One decision site, so
    // the informational gate and the editing gate cannot drift apart — see
    // `OwnerEditGate`.
    let edit_gate = use_memo(move || {
        let room_vk = EDIT_ROOM_MODAL.read().room;
        match (editing_room.read().as_ref(), room_vk) {
            (Some(room_data), Some(room_vk)) => OwnerEditGate::for_room(room_data, &room_vk),
            _ => OwnerEditGate::DENIED,
        }
    });

    // Informational only: the leave warning, and whether the owner-only secret
    // row exists at all. Never an editing affordance — see `user_can_edit`.
    let user_is_owner = use_memo(move || edit_gate.read().is_owner);

    // Whether this device can actually PERFORM an owner edit. Gating the
    // editable affordances on this rather than on `user_is_owner` is what stops
    // a key-less owner being offered controls whose save would then bail with
    // only a log line (review finding R4).
    let user_can_edit = use_memo(move || edit_gate.read().can_edit);

    let on_close_edit_room = use_callback(move |_| {
        crate::util::defer(move || {
            EDIT_ROOM_MODAL.write().room = None;
        });
    });

    // Render the modal if room configuration is available
    if let Some(config) = room_config.clone().read().deref() {
        rsx! {
            // Modal backdrop
            div {
                class: "fixed inset-0 z-50 flex items-center justify-center",
                crate::modal_a11y::DialogA11yGuard {
                    dialog_id: "edit-room-modal".to_string(),
                    on_close: Some(on_close_edit_room),
                }
                // Overlay
                div {
                    class: "absolute inset-0 bg-black/50",
                    // Signal mutation from an event handler must be deferred
                    // (dioxus-signal-safety: direct writes here are the Firefox
                    // mobile RefCell re-entrancy crash path).
                    onclick: move |_| {
                        crate::util::defer(move || {
                            EDIT_ROOM_MODAL.write().room = None;
                        });
                    }
                }
                // Modal content
                div {
                    id: "edit-room-modal",
                    "data-testid": "edit-room-modal",
                    role: "dialog",
                    "aria-modal": "true",
                    "aria-labelledby": "edit-room-modal-title",
                    tabindex: "-1",
                    class: "relative z-10 w-full max-w-md mx-4 bg-panel rounded-xl shadow-xl border border-border max-h-[90vh] overflow-y-auto",
                    div {
                        class: "p-6",
                        h1 {
                            id: "edit-room-modal-title",
                            class: "text-[16px] font-semibold text-text mb-4",
                            "Room Details"
                        }

                        // A key-less owner gets the read-only modal. Say why,
                        // rather than leaving every control unexplainedly
                        // disabled (review finding R4). Plain conditional
                        // markup — no new signal, no new modal.
                        if *user_is_owner.read() && !*user_can_edit.read() {
                            p {
                                "data-testid": "edit-room-no-key-notice",
                                class: "mb-4 px-3 py-2 rounded-lg bg-warning-bg border-l-[3px] border-warning text-text text-sm",
                                "This device doesn't hold your key for this room, so you can't change its settings here."
                            }
                        }

                        // Everyone else sees the same greyed-out fields; say why.
                        if !*user_is_owner.read() {
                            p {
                                "data-testid": "edit-room-not-owner-notice",
                                class: "mb-4 text-sm text-text-muted",
                                "Only the room owner can change the room name, description and limits."
                            }
                        }

                        // Public link (freenet/river#513): shown at the top of Room Details
                        // so owners and members can copy and share a public room without
                        // scrolling past numeric room configuration limits.
                        if let Some(room_data) = editing_room.read().as_ref() {
                            if room_data.room_state.configuration.configuration.privacy_mode == PrivacyMode::Public {
                                div {
                                    class: "mb-4",
                                    div {
                                        class: "block text-sm font-medium text-text-muted mb-1",
                                        "Public link"
                                    }
                                    div {
                                        class: "flex items-center gap-2",
                                        span {
                                            "data-testid": "room-public-link-text",
                                            class: "flex-1 min-w-0 px-3 py-2 bg-surface border border-border rounded-xl text-text-muted text-[13px] font-mono break-all select-text",
                                            "{crate::public_room::public_room_link(&room_data.owner_vk)}"
                                        }
                                        CopyButton {
                                            value: crate::public_room::public_room_link(&room_data.owner_vk),
                                            testid: "room-public-link-copy-button",
                                            label: "Copy public link",
                                        }
                                    }
                                    p { class: "mt-1 text-[13px] text-text-muted",
                                        "Anyone with this link can read the room. They cannot post until they join."
                                    }
                                    ShortLinkCopy { owner_vk: room_data.owner_vk }
                                }
                            }
                        }

                        RoomNameField {
                            config: config.clone(),
                            is_owner: *user_can_edit.read()
                        }

                        RoomDescriptionField {
                            config: config.clone(),
                            is_owner: *user_can_edit.read()
                        }

                        // Member capacity
                        if let Some(room_data) = editing_room.read().as_ref() {
                            {
                                let member_count = room_data.room_state.members.members.len();
                                let max_members = config.max_members;
                                let is_full = member_count >= max_members;
                                rsx! {
                                    MaxMembersField {
                                        member_count: member_count,
                                        max_members: max_members,
                                        is_full: is_full,
                                        is_owner: *user_can_edit.read(),
                                        config: config.clone(),
                                    }
                                }
                            }
                        }

                        // Numeric configuration fields (owner-only, and only
                        // when this device can sign the resulting config edit)
                        if *user_can_edit.read() {
                            NumericConfigField {
                                label: "Max Recent Messages",
                                value: config.max_recent_messages,
                                config: config.clone(),
                                field: ConfigField::MaxRecentMessages,
                            }
                            NumericConfigField {
                                label: "Max Message Size (bytes)",
                                value: config.max_message_size,
                                config: config.clone(),
                                field: ConfigField::MaxMessageSize,
                            }
                            NumericConfigField {
                                label: "Max User Bans",
                                value: config.max_user_bans,
                                config: config.clone(),
                                field: ConfigField::MaxUserBans,
                            }
                            NumericConfigField {
                                label: "Max Nickname Size",
                                value: config.max_nickname_size,
                                config: config.clone(),
                                field: ConfigField::MaxNicknameSize,
                            }
                            NumericConfigField {
                                label: "Max Room Name Size",
                                value: config.max_room_name,
                                config: config.clone(),
                                field: ConfigField::MaxRoomName,
                            }
                            NumericConfigField {
                                label: "Max Room Description Size",
                                value: config.max_room_description,
                                config: config.clone(),
                                field: ConfigField::MaxRoomDescription,
                            }
                        }

                        // Open admission: Public rooms, and only where this
                        // device can sign the resulting config edit.
                        if crate::util::open_admission::show_edit_control(
                            &config.privacy_mode,
                            *user_can_edit.read(),
                            config.public_admission.is_some(),
                            crate::util::open_admission::OPEN_ACTIONS_ENABLED,
                        ) {
                            AnyoneCanJoinField { config: config.clone() }
                        }
                        if crate::util::open_admission::show_listed_control(
                            &config.privacy_mode,
                            *user_can_edit.read(),
                            config.public_admission.is_some(),
                        ) {
                            ListInDiscoverField { config: config.clone() }
                        }
                        // The raid control: for a room that is already open, even in a
                        // release build (it is defensive, like closing).
                        if crate::util::open_admission::show_harder_control(
                            &config.privacy_mode,
                            *user_can_edit.read(),
                            config.public_admission.is_some(),
                        ) {
                            MakeJoiningHarderField { config: config.clone() }
                        }

                        // Read-only room info
                        if let Some(room_data) = editing_room.read().as_ref() {
                            // Room Public Key
                            div {
                                class: "mt-4",
                                label {
                                    r#for: "room-public-key-input",
                                    class: "block text-sm font-medium text-text-muted mb-1",
                                    title: "Ed25519 public key (Curve25519 elliptic curve)",
                                    "Room Public Key"
                                }
                                div {
                                    class: "flex items-center gap-2",
                                    input {
                                        id: "room-public-key-input",
                                        r#type: "text",
                                        readonly: true,
                                        "data-testid": "room-public-key-input",
                                        title: "Ed25519 public key (Curve25519 elliptic curve)",
                                        // `select-text`, NOT `select-all` — see the note on
                                        // `CopyButton` below. `user-select: all` makes this
                                        // field completely unselectable in Firefox.
                                        class: "flex-1 min-w-0 px-3 py-2 bg-surface border border-border rounded-xl text-text-muted text-[13px] font-mono cursor-text select-text",
                                        value: "{bs58::encode(room_data.owner_vk.as_bytes()).into_string()}"
                                    }
                                    CopyButton {
                                        value: bs58::encode(room_data.owner_vk.as_bytes()).into_string(),
                                        testid: "room-public-key-copy-button",
                                        label: "Copy room public key",
                                    }
                                }
                            }
                            // Contract ID
                            div {
                                class: "mt-4",
                                label {
                                    r#for: "contract-id-input",
                                    class: "block text-sm font-medium text-text-muted mb-1",
                                    "Contract ID"
                                }
                                div {
                                    class: "flex items-center gap-2",
                                    input {
                                        id: "contract-id-input",
                                        r#type: "text",
                                        readonly: true,
                                        "data-testid": "contract-id-input",
                                        // `select-text`, NOT `select-all` — see `CopyButton`.
                                        class: "flex-1 min-w-0 px-3 py-2 bg-surface border border-border rounded-xl text-text-muted text-[13px] font-mono cursor-text select-text",
                                        value: "{room_data.contract_key.id()}"
                                    }
                                    CopyButton {
                                        value: room_data.contract_key.id().to_string(),
                                        testid: "contract-id-copy-button",
                                        label: "Copy contract ID",
                                    }
                                }
                            }

                            // Room ID: the short handle, to tell rooms of one name apart.
                            div {
                                class: "mt-4",
                                "data-testid": "room-id",
                                div {
                                    class: "block text-sm font-medium text-text-muted mb-1",
                                    title: "A short ID for this room. Two rooms can share a name, but their IDs differ.",
                                    "Room ID"
                                }
                                div {
                                    class: "flex items-center gap-2",
                                    span {
                                        "data-testid": "room-id-text",
                                        class: "flex-1 min-w-0 px-3 py-2 bg-surface border border-border rounded-xl text-text-muted text-[13px] font-mono break-all select-text",
                                        "{crate::short_resolve::room_id_text(&room_data.owner_vk)}"
                                    }
                                    CopyButton {
                                        value: crate::short_resolve::room_id_text(&room_data.owner_vk),
                                        testid: "room-id-copy-button",
                                        label: "Copy room ID",
                                    }
                                }
                            }

                            // Secret Version (only for private rooms)
                            {
                                let is_private = room_data.room_state.configuration.configuration.privacy_mode == PrivacyMode::Private;
                                // Rotation derives AND signs the new secret, so
                                // it needs the private half, not just ownership
                                // (review finding R4). The button stays visible
                                // for a key-less owner but is disabled with an
                                // explanatory title — this row has no error
                                // surface of its own, and silently offering a
                                // control that only logs on failure is the bug.
                                // Same decision function as the modal-level
                                // gates above: `is_owner` here is exactly
                                // `room_data.is_self_owner()`.
                                let gate = OwnerEditGate::for_room(room_data, &room_data.owner_vk);
                                let is_owner = gate.is_owner;
                                let can_rotate = gate.can_edit;
                                let rotate_title = if can_rotate {
                                    "Rotate room secret now (e.g., after suspecting a leak). The delegate also rotates automatically when the member set changes."
                                } else {
                                    "This device doesn't hold your key for this room, so it can't rotate the secret."
                                };
                                let secret_version = room_data.room_state.secrets.current_version;
                                let owner_vk = room_data.owner_vk;

                                if is_private {
                                    Some(rsx! {
                                        div {
                                            class: "mt-4",
                                            label {
                                                r#for: "secret-version-input",
                                                class: "block text-sm font-medium text-text-muted mb-1",
                                                "Secret Version"
                                            }
                                            div {
                                                class: "flex items-center gap-2",
                                                input {
                                                    id: "secret-version-input",
                                                    r#type: "text",
                                                    readonly: true,
                                                    "data-testid": "secret-version-input",
                                                    // `select-text`, NOT `select-all` — see `CopyButton`.
                                                    class: "flex-1 min-w-0 px-3 py-2 bg-surface border border-border rounded-xl text-text-muted text-[13px] font-mono cursor-text select-text",
                                                    value: "{secret_version}"
                                                }
                                                if is_owner {
                                                    // Manual "Rotate" button restored in #228 PR 2 v2.
                                                    // The original PR removed this on the assumption the
                                                    // chat delegate would drive all rotation, but the
                                                    // delegate path runs asynchronously via
                                                    // ContractNotification — too slow for an explicit
                                                    // owner action. Both UI rotate (here) and delegate
                                                    // rotate use `derive_room_secret` and seal with
                                                    // `pq_secrets::owner_distribution`, so concurrent
                                                    // rotation produces byte-identical wraps and blobs
                                                    // and the contract keeps one version record by its
                                                    // tie-break (private-rooms.md).
                                                    button {
                                                        class: "px-3 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                                                        title: "{rotate_title}",
                                                        disabled: !can_rotate,
                                                        onclick: move |_| {
                                                            crate::util::defer(move || {
                                                                let mut applied = false;
                                                                ROOMS.with_mut(|rooms| {
                                                                    if let Some(room_data_mut) = rooms.map.get_mut(&owner_vk) {
                                                                        // Rotating may first publish the owner's
                                                                        // post-quantum key, so the parent state is
                                                                        // taken after it.
                                                                        let rotation = room_data_mut.rotate_secret();
                                                                        let captured_state = room_data_mut.room_state.clone();
                                                                        match rotation {
                                                                            Ok(secrets_delta) => {
                                                                                let delta = ChatRoomStateV1Delta {
                                                                                    secrets: Some(secrets_delta),
                                                                                    ..Default::default()
                                                                                };
                                                                                if let Err(e) = ComposableState::apply_delta(
                                                                                    &mut room_data_mut.room_state,
                                                                                    &captured_state,
                                                                                    &ChatRoomParametersV1 { owner: owner_vk },
                                                                                    &Some(delta),
                                                                                ) {
                                                                                    error!("Failed to apply manual rotation delta: {:?}", e);
                                                                                } else {
                                                                                    info!("Manual rotation succeeded");
                                                                                    // #310: apply_delta re-runs the public-only
                                                                                    // actions-state rebuild; re-derive private
                                                                                    // edits/reactions with decryption.
                                                                                    room_data_mut.rebuild_private_actions_state();
                                                                                    applied = true;
                                                                                }
                                                                            }
                                                                            Err(e) => {
                                                                                error!("Manual rotation failed: {}", e);
                                                                            }
                                                                        }
                                                                    }
                                                                });
                                                                if applied {
                                                                    crate::components::app::mark_needs_sync(owner_vk);
                                                                }
                                                            });
                                                        },
                                                        "Rotate"
                                                    }
                                                }
                                            }
                                        }
                                    })
                                } else {
                                    None
                                }
                            }
                        }

                        // Leave Room Section
                        if *show_leave_confirmation.read() {
                            div {
                                class: "bg-warning-bg border-l-[3px] border-warning rounded-lg p-4 mt-4",
                                p {
                                    class: "text-[15px] text-text mb-3",
                                    if *user_is_owner.read() {
                                        "Warning: You are the owner of this room. Leaving will permanently delete it for you. Other members might retain access if they have the contract key, but coordination will be lost."
                                    } else {
                                        "Are you sure you want to leave this room? This action cannot be undone."
                                    }
                                }
                                div {
                                    class: "flex gap-3",
                                    button {
                                        class: "px-4 py-2 bg-danger hover:bg-danger-hover text-white font-medium rounded-lg transition-colors",
                                        onclick: move |_| {
                                            // Read the room_vk first and drop the read borrow
                                            let room_vk_to_remove = EDIT_ROOM_MODAL.read().room;

                                            if let Some(room_vk) = room_vk_to_remove {
                                                // Defer signal mutations to a clean execution
                                                // context to prevent RefCell re-entrant borrow panics.
                                                crate::util::defer(move || {
                                                    // `leave_room` removes from `map` AND adds the
                                                    // owner VK to `removed_rooms`. The tombstone
                                                    // is what makes leave survive across reloads /
                                                    // legacy-delegate merges (freenet/river#247).
                                                    drop_queued_edits(&room_vk);
                                                    ROOMS.write().leave_room(room_vk);
                                                    crate::message_history::forget(room_vk);
                                                    // Unsent messages go with the room.
                                                    crate::components::conversation::clear_outbox_for_room_now(room_vk);

                                                    // Leaving cancels any earlier same-session
                                                    // rejoin intent, so a later background content
                                                    // update can't resurrect this room on a stale
                                                    // rejoin flag (freenet/river#345 round-9,
                                                    // skeptical/big-picture review).
                                                    crate::components::app::chat_delegate::clear_room_rejoined(&room_vk);

                                                    // Check and potentially clear CURRENT_ROOM
                                                    if CURRENT_ROOM.read().owner_key == Some(room_vk) {
                                                        crate::public_room::close();
                                                        CURRENT_ROOM.write().owner_key = None;
                                                    }

                                                    // Close the modal *last*
                                                    EDIT_ROOM_MODAL.write().room = None;

                                                    // Save updated rooms (including the tombstone)
                                                    // to delegate storage.
                                                    info!("Room removed, saving to delegate");
                                                    spawn(async move {
                                                        if let Err(e) = save_rooms_to_delegate().await {
                                                            error!("Failed to save rooms after removal: {}", e);
                                                        }
                                                    });
                                                });
                                            }
                                            // Reset confirmation state regardless
                                            show_leave_confirmation.set(false);
                                        },
                                        "Confirm Leave"
                                    }
                                    button {
                                        class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                                        onclick: move |_| show_leave_confirmation.set(false),
                                        "Cancel"
                                    }
                                }
                            }
                        } else {
                             // Only show Leave button if not confirming
                            div {
                                class: "mt-4",
                                button {
                                    "data-testid": "edit-room-leave-button",
                                    class: "px-4 py-2 border border-danger text-danger hover:bg-error-bg rounded-lg transition-colors",
                                    onclick: move |_| show_leave_confirmation.set(true),
                                    "Leave Room"
                                }
                            }
                        }
                    }
                    // Close button
                    button {
                        r#type: "button",
                        "data-testid": "edit-room-close-button",
                        class: "absolute top-3 right-3 p-1 text-text-muted hover:text-text transition-colors",
                        title: "Close dialog",
                        "aria-label": "Close dialog",
                        // Deferred close — same signal-safety rule as the
                        // backdrop handler above.
                        onclick: move |_| {
                            crate::util::defer(move || {
                                EDIT_ROOM_MODAL.write().room = None;
                            });
                        },
                        span { "aria-hidden": "true", "✕" }
                    }
                }
            }
        }
    } else {
        rsx! {}
    }
}

/// Copy-to-clipboard button for the read-only key fields above.
///
/// # Why those inputs are `select-text` and must never be `select-all`
///
/// The Room Public Key / Contract ID / Secret Version inputs used Tailwind's
/// `select-all` (`user-select: all`), which made them impossible to select or
/// copy by hand in Firefox: click-drag selected nothing, double-click selected
/// nothing (freenet/river#537). Firefox parses the declaration — the computed
/// value really is `all` — but selecting inside an `<input>` under it yields a
/// zero-length selection, so `Ctrl+C` copies nothing. Chromium and WebKit
/// instead select the whole value, which is why this looked Firefox-specific.
///
/// Measured with a standalone repro driven by Playwright (characters selected
/// by a click-drag across the field, then by a double-click):
///
/// | input rule                | Firefox | Chromium | WebKit |
/// |---------------------------|---------|----------|--------|
/// | `user-select: all`        |   **0** |       44 |     44 |
/// | `user-select: text`       |      44 |       44 |     44 |
///
/// So the fields declare `select-text` explicitly rather than relying on the
/// `auto` default. Do NOT "restore" `select-all` — it re-breaks Firefox.
/// Pinned by `ui/tests/room-info-key-selection.spec.ts`, which runs against
/// Firefox in CI.
///
/// This is a child component rather than inline markup because the "Copied!"
/// feedback needs `use_signal`, and the fields render inside an `if let`
/// branch where a hook call would be conditional.
#[component]
pub(crate) fn CopyButton(value: String, testid: String, label: String) -> Element {
    let mut copied = use_signal(|| false);
    let value_for_clipboard = value.clone();

    rsx! {
        button {
            r#type: "button",
            "data-testid": "{testid}",
            "aria-label": "{label}",
            title: "{label}",
            class: "flex-shrink-0 px-3 py-2 bg-surface hover:bg-surface-hover border border-border rounded-lg text-text-muted hover:text-text text-[15px] transition-colors flex items-center gap-1.5",
            onclick: move |_| {
                crate::util::copy_to_clipboard(&value_for_clipboard);
                copied.set(true);
            },
            Icon { icon: FaCopy, width: 12, height: 12 }
            span { if *copied.read() { "Copied!" } else { "Copy" } }
        }
    }
}

/// The room's stored description, decrypted with whatever room secrets are
/// available locally.
///
/// Kept out of the render body deliberately. It clones the room's whole secret
/// set and runs an ECIES unseal, and now that `oninput` re-renders the field on
/// every keystroke (freenet/river#564) that would be per-character work on the
/// typing path. It is only needed to seed the editing signal when the field
/// mounts.
///
/// Must not call any hook: it runs inside `use_signal`'s initializer, which
/// evaluates while the scope's hook list is mutably borrowed.
fn stored_description(config: &Configuration) -> String {
    let owner_key = modal_room();
    let secrets = ROOMS
        .try_read()
        .ok()
        .and_then(|rooms| {
            owner_key
                .and_then(|key| rooms.map.get(&key))
                .map(|room_data| room_data.secrets.clone())
        })
        .unwrap_or_default();
    config
        .display
        .description
        .as_ref()
        .map(|sealed| unseal_text_or_placeholder(sealed, &secrets))
        .unwrap_or_default()
}

#[component]
fn RoomDescriptionField(config: Configuration, is_owner: bool) -> Element {
    let seed_config = config.clone();
    let mut description = use_signal(move || stored_description(&seed_config));
    // Whether the owner has typed in this field. The field shows what the room
    // held when it opened, which may be out of date by now (changed on another
    // device) or a placeholder for text this device cannot read; submitting it
    // untouched would put that text over the room's real one. An untouched field
    // is no edit.
    let mut touched = use_signal(|| false);
    // What the field showed when it opened; a `change` carrying anything else
    // is the owner's edit (see `RoomNameField`).
    let initial = use_hook(|| description.peek().clone());
    let config_error = use_signal(|| None::<String>);

    let update_description = move |evt: Event<FormData>| {
        if !is_owner {
            return;
        }

        let new_desc = evt.value().to_string();
        description.set(new_desc.clone());
        if new_desc != initial {
            touched.set(true);
        }
        if !*touched.peek() {
            return;
        }

        let Some(owner_key) = modal_room() else {
            return;
        };

        // Sealed when signed, with the room's secret as it is THEN (privacy guard
        // for freenet/river#299: a private room never publishes plaintext). A
        // refusal for a missing secret keeps what was typed, so a retry is one
        // keystroke away.
        submit_config_edit(
            owner_key,
            "Room description",
            set_description(new_desc),
            move |refusal| report_edit_result(config_error, refusal),
        );
    };

    rsx! {
        div { class: "mb-4",
            label {
                r#for: "room-description-input",
                class: "block text-sm font-medium text-text-muted mb-2",
                "Room Description"
            }
            textarea {
                id: "room-description-input",
                "data-testid": "room-description-input",
                class: "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text placeholder-text-muted focus:outline-none focus:border-text-muted disabled:opacity-50 disabled:cursor-not-allowed resize-y",
                rows: "3",
                placeholder: "Optional room description",
                value: "{description}",
                readonly: !is_owner,
                disabled: !is_owner,
                // Track the live value on every keystroke (freenet/river#564).
                // `value` is a VOLATILE attribute in dioxus-html, so dioxus
                // re-writes it to the DOM on every re-render even when the
                // rendered string is unchanged (dioxus-core
                // `diff/node.rs:463`), and the interpreter then assigns
                // `node.value = value` whenever the live DOM value differs
                // (`set_attribute.ts:31`). With `onchange` alone the signal
                // still held the pre-typing text, so each re-render reset the
                // textarea and the owner lost whatever they had typed but not
                // yet committed. Tracking the live value makes the re-write a
                // no-op, which is why the sibling name field never had this.
                //
                // As shipped, the re-render came on every room-state write:
                // this component read CURRENT_ROOM and ROOMS in its render
                // body. It no longer does (that moved into
                // `stored_description`, called from the `use_signal` seed), so
                // today the trigger is a `config`/`is_owner` prop change. The
                // handler is required either way: `oninput` makes the field
                // correct under ANY re-render, which is the point, since the
                // trigger is never local to the component.
                // Guarded like `update_description` below. The field is
                // `disabled` for non-owners so this cannot fire from real
                // input, but leaving the signal un-tracked for them is the
                // correct behaviour: the volatile re-write then restores the
                // stored value rather than letting a synthetic event drift the
                // display away from what is actually saved.
                oninput: move |evt: Event<FormData>| {
                    if is_owner {
                        description.set(evt.value().to_string());
                        touched.set(true);
                    }
                },
                onchange: update_description,
            }
            ConfigError { error: config_error() }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
#[allow(clippy::enum_variant_names)]
enum ConfigField {
    MaxRecentMessages,
    MaxMessageSize,
    MaxUserBans,
    MaxNicknameSize,
    MaxRoomName,
    MaxRoomDescription,
}

impl ConfigField {
    fn input_id(self) -> &'static str {
        match self {
            Self::MaxRecentMessages => "room-config-max-recent-messages",
            Self::MaxMessageSize => "room-config-max-message-size",
            Self::MaxUserBans => "room-config-max-user-bans",
            Self::MaxNicknameSize => "room-config-max-nickname-size",
            Self::MaxRoomName => "room-config-max-room-name",
            Self::MaxRoomDescription => "room-config-max-room-description",
        }
    }

    fn set(self, cfg: &mut Configuration, val: usize) {
        match self {
            Self::MaxRecentMessages => cfg.max_recent_messages = val,
            Self::MaxMessageSize => cfg.max_message_size = val,
            Self::MaxUserBans => cfg.max_user_bans = val,
            Self::MaxNicknameSize => cfg.max_nickname_size = val,
            Self::MaxRoomName => cfg.max_room_name = val,
            Self::MaxRoomDescription => cfg.max_room_description = val,
        }
    }
}

#[component]
fn NumericConfigField(
    label: &'static str,
    value: usize,
    config: Configuration,
    field: ConfigField,
) -> Element {
    // What the owner has typed and not yet had saved. None shows the stored value,
    // so the field follows the room's state, not only what was last typed.
    let mut typed = use_signal(|| None::<String>);
    let config_error = use_signal(|| None::<String>);

    let update_value = move |evt: Event<FormData>| {
        let new_val_str = evt.value().to_string();
        typed.set(Some(new_val_str.clone()));
        crate::util::defer(move || {
            crate::util::try_set(config_error, None);
        });

        let Ok(new_val) = new_val_str.parse::<usize>() else {
            return;
        };
        // Not compared with the value on screen: that leaves out edits still
        // waiting or being signed, so a change back to the shown value would be
        // dropped. A real no-op is skipped when the edit is signed.
        if new_val == 0 {
            return;
        }

        info!("Updating {label} to {new_val}");

        let Some(owner_key) = modal_room() else {
            return;
        };
        submit_config_edit(
            owner_key,
            label,
            move |c, _| {
                field.set(c, new_val);
                Ok(())
            },
            move |refusal| {
                let submitted = new_val_str.clone();
                crate::util::defer(move || {
                    // Saved: show the stored value again, unless the owner has typed
                    // something else since. Refused: keep what was typed. The field
                    // may be gone by now (the dialog closed).
                    if refusal.is_none() {
                        let unchanged = typed
                            .try_peek()
                            .map(|t| t.as_deref() == Some(submitted.as_str()))
                            .unwrap_or(false);
                        if unchanged {
                            crate::util::try_set(typed, None);
                        }
                    }
                    report_edit_result_now(config_error, refusal);
                })
            },
        );
    };

    let shown = typed().unwrap_or_else(|| value.to_string());
    let input_id = field.input_id();

    rsx! {
        div { class: "mb-4",
            label {
                r#for: "{input_id}",
                class: "block text-sm font-medium text-text-muted mb-2",
                "{label}"
            }
            input {
                id: "{input_id}",
                r#type: "number",
                min: "1",
                class: "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text focus:outline-none focus:border-text-muted",
                value: "{shown}",
                // Track the live value so a re-render cannot reset the field
                // mid-typing (freenet/river#564). See the RoomDescriptionField
                // textarea above for the full mechanism: `value` is volatile,
                // so it is re-written to the DOM on every re-render, and this
                // field re-renders whenever its `config` prop changes.
                oninput: move |evt: Event<FormData>| typed.set(Some(evt.value().to_string())),
                onchange: update_value,
            }
            ConfigError { error: config_error() }
        }
    }
}

/// The edit that turns open admission `on` or off. Made against the room as it
/// is when it is signed: a closed room is not opened unless this build can open
/// rooms (`open_enabled`), whatever asked, so a queued edit cannot get around it.
fn admission_edit(
    on: bool,
    open_enabled: bool,
) -> impl Fn(&mut Configuration, &EditCtx) -> Result<(), String> {
    move |c, _| {
        if !crate::util::open_admission::open_allowed(
            on,
            c.public_admission.is_some(),
            open_enabled,
        ) {
            return Err(crate::util::open_admission::OPEN_NOT_AVAILABLE.to_string());
        }
        crate::util::open_admission::apply_admission(c, on);
        Ok(())
    }
}

/// Whether the question the owner was asked (`confirming`: true is "turn on")
/// has already been answered by the room: its policy now is what was asked for.
fn confirm_withdrawn(confirming: Option<bool>, is_open: bool) -> bool {
    confirming == Some(is_open)
}

/// An open or close that was refused as "changed elsewhere" because the room
/// changed while it was being signed: if the room now is as asked (a random
/// epoch means two opens never look equal), that is success, not a refusal.
/// `is_open_now` is `None` when the room's state could not be read (the room is
/// gone, or the read failed): then the refusal stands.
fn settle_admission_refusal(
    refusal: Option<String>,
    asked_on: bool,
    is_open_now: Option<bool>,
) -> Option<String> {
    match refusal {
        Some(r)
            if (r == CHANGED_ELSEWHERE || r == SECRET_CHANGED) && is_open_now == Some(asked_on) =>
        {
            None
        }
        other => other,
    }
}

/// The edit that sets `listed` on an open public room's policy. Refuses if the
/// room is private or closed by the time the edit is signed.
fn listed_edit(listed: bool) -> impl Fn(&mut Configuration, &EditCtx) -> Result<(), String> {
    move |c, _| {
        if c.privacy_mode != river_core::room_state::privacy::PrivacyMode::Public
            || c.public_admission.is_none()
        {
            return Err(crate::util::open_admission::LISTED_REQUIRES_OPEN.to_string());
        }
        crate::util::open_admission::apply_listed(c, listed);
        Ok(())
    }
}

/// Settle a `listed` refusal as success if another device moved the room to
/// the same `listed` state meanwhile.
fn settle_listed_refusal(
    refusal: Option<String>,
    asked_listed: bool,
    listed_now: Option<bool>,
) -> Option<String> {
    match refusal {
        Some(r)
            if (r == CHANGED_ELSEWHERE || r == SECRET_CHANGED)
                && listed_now == Some(asked_listed) =>
        {
            None
        }
        other => other,
    }
}

/// Whether the room `owner_key` is open and listed in Discover right now;
/// `None` if it is gone, closed, or the read failed.
fn room_listed_state(owner_key: &VerifyingKey) -> Option<bool> {
    let rooms = ROOMS.try_read().ok()?;
    rooms.map.get(owner_key).and_then(|r| {
        let cfg = &r.room_state.configuration.configuration;
        (cfg.privacy_mode == river_core::room_state::privacy::PrivacyMode::Public)
            .then_some(cfg.public_admission.as_ref())
            .flatten()
            .map(|p| p.listed)
    })
}

/// Whether the room `owner_key` has an open-admission policy right now; `None`
/// if it is not there or the read failed. It reads the room the edit was for,
/// not whichever room the dialog shows by the time the edit finishes.
fn room_open_state(owner_key: &VerifyingKey) -> Option<bool> {
    let rooms = ROOMS.try_read().ok()?;
    rooms.map.get(owner_key).map(|r| {
        r.room_state
            .configuration
            .configuration
            .public_admission
            .is_some()
    })
}

/// Owner control for open admission. Turning it on or off asks first: opening
/// shows what an unwatched open room risks, closing says it clears the open
/// members and their provisional bans. Either way it then signs one config
/// edit, applied to the configuration the room holds at that moment.
#[component]
fn AnyoneCanJoinField(config: Configuration) -> Element {
    use crate::util::open_admission::{
        ANYONE_CAN_JOIN_WARNING, TURN_OFF_CONFIRMATION, TURN_ON_CONFIRMATION,
    };
    let config_error = use_signal(|| None::<String>);
    // What the owner was asked (true: turn on). The question is withdrawn when
    // the room's policy already is what it asked for (changed from elsewhere),
    // which also keeps an unrelated edit that lands meanwhile from dropping it.
    let confirming = use_signal(|| None::<bool>);
    let is_on = config.public_admission.is_some();
    let pending = confirming().filter(|on| *on != is_on);
    // A question the room has already answered (its policy changed elsewhere)
    // is cleared, so it cannot come back if the policy flips again.
    if confirm_withdrawn(confirming(), is_on) {
        crate::util::defer(move || {
            crate::util::try_set(confirming, None);
        });
    }
    let no_pow = config
        .public_admission
        .as_ref()
        .is_some_and(|p| p.pow.is_none());

    // Signs one config edit; the refusal (if any) shows under the checkbox.
    let commit = move |on: bool| {
        let Some(owner_key) = modal_room() else {
            return;
        };
        submit_config_edit(
            owner_key,
            "Anyone can join",
            admission_edit(on, crate::util::open_admission::OPEN_ACTIONS_ENABLED),
            move |refusal| {
                let refusal = settle_admission_refusal(refusal, on, room_open_state(&owner_key));
                report_edit_result(config_error, refusal)
            },
        );
    };

    rsx! {
        div { class: "mb-4",
            label { class: "flex items-center gap-3 cursor-pointer",
                AnyoneCanJoinBox {
                    is_on,
                    on_toggle: move |want_on: bool| {
                        // Nothing is signed until the owner confirms.
                        crate::util::defer(move || { crate::util::try_set(confirming, Some(want_on)); });
                    },
                }
                span { class: "text-sm font-medium text-text", "Anyone can join (needs moderation)" }
            }
            if is_on {
                p { class: "mt-1 text-xs text-text-muted", "{ANYONE_CAN_JOIN_WARNING}" }
            }
            if no_pow {
                p {
                    "data-testid": "edit-room-anyone-can-join-no-pow",
                    class: "mt-1 text-xs text-text-muted",
                    "This room's policy has no proof-of-work set, so nobody can join by solving a puzzle."
                }
            }
            if let Some(want_on) = pending {
                div {
                    "data-testid": "edit-room-anyone-can-join-confirm",
                    class: "mt-2 p-3 bg-surface border border-border rounded-xl",
                    p { class: "text-sm text-text mb-2",
                        if want_on { "{TURN_ON_CONFIRMATION}" } else { "{TURN_OFF_CONFIRMATION}" }
                    }
                    div { class: "flex gap-2",
                        button {
                            "data-testid": "edit-room-anyone-can-join-confirm-button",
                            class: "px-3 py-1.5 rounded-lg text-sm font-semibold bg-danger text-white",
                            onclick: move |_| {
                                crate::util::defer(move || {
                                    crate::util::try_set(confirming, None);
                                    commit(want_on);
                                });
                            },
                            if want_on { "Let anyone join" } else { "Turn off" }
                        }
                        button {
                            "data-testid": "edit-room-anyone-can-join-cancel-button",
                            class: "px-3 py-1.5 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface-hover",
                            onclick: move |_| {
                                crate::util::defer(move || { crate::util::try_set(confirming, None); });
                            },
                            "Cancel"
                        }
                    }
                }
            }
            ConfigError { error: config_error() }
        }
    }
}

/// What the owner was asked in the raid control.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RaidStep {
    Harder,
    Easier,
    NewRound,
}

/// A question put to the owner: the step and the difficulty it was asked FOR,
/// captured when the button was clicked. Confirming applies exactly this, so a
/// confirm made after the room moved on does not step further.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RaidQuestion {
    step: RaidStep,
    bits: u8,
}

/// Whether a pending question no longer applies to the room as it is now
/// (another device changed the difficulty): it is withdrawn, like
/// [`confirm_withdrawn`] for the open toggle, so the box never states an action
/// the room has already passed.
fn raid_withdrawn(q: RaidQuestion, current: u8) -> bool {
    match q.step {
        RaidStep::Harder => current >= q.bits,
        RaidStep::Easier => current <= q.bits,
        RaidStep::NewRound => current != q.bits,
    }
}

/// The note that settles a raid edit that did not apply because the room is
/// already as asked: the mutation's own "already" refusal, or a "changed
/// elsewhere" whose room now (`bits_now`, read by owner key) is at least that
/// hard (harder) or at most that easy (easier). A new round has no state to
/// compare, so its conflict stands as an error.
fn raid_settled(refusal: &str, q: RaidQuestion, bits_now: Option<u8>) -> Option<&'static str> {
    use crate::util::open_admission::{ALREADY_EASY, ALREADY_THERE};
    if refusal == ALREADY_THERE {
        return Some(ALREADY_THERE);
    }
    if refusal == ALREADY_EASY {
        return Some(ALREADY_EASY);
    }
    if refusal != CHANGED_ELSEWHERE {
        return None;
    }
    match (q.step, bits_now) {
        (RaidStep::Harder, Some(now)) if now >= q.bits => Some(ALREADY_THERE),
        (RaidStep::Easier, Some(now)) if now <= q.bits => Some(ALREADY_EASY),
        _ => None,
    }
}

/// The difficulty of the open policy of room `owner_key` right now; `None` if the
/// room is gone, closed, or the read failed.
fn room_difficulty(owner_key: &VerifyingKey) -> Option<u8> {
    let rooms = ROOMS.try_read().ok()?;
    rooms
        .map
        .get(owner_key)?
        .room_state
        .configuration
        .configuration
        .public_admission
        .as_ref()?
        .pow
        .as_ref()
        .map(|p| p.difficulty_bits)
}

/// What the confirmation says. Exact: under a new epoch every newcomer's entry
/// stops satisfying the policy and their messages go with them (a provisional
/// author's message is kept only while its author's entry stands), and a proof
/// made earlier passes again only by chance, about once in 2^bits.
fn raid_confirmation(q: RaidQuestion, current: u8) -> String {
    use crate::util::open_admission::phone_wait_phrase;
    let wait = phone_wait_phrase(q.bits);
    let bits = q.bits;
    let removal = format!(
        "Everyone who joined without an invitation is removed from the room now, \
         together with their messages, and a proof solved earlier no longer works \
         (it would pass only by chance, about once in 2^{bits}): they have to solve the new \
         puzzle to come back. Invited members and their messages are not touched."
    );
    match q.step {
        RaidStep::Harder => {
            format!("Joining goes from {current} to {bits} bits ({wait}), and the puzzle starts over. {removal}")
        }
        RaidStep::NewRound => {
            format!("The puzzle starts over at {bits} bits ({wait}). {removal}")
        }
        RaidStep::Easier => format!(
            "Joining goes from {current} back to {bits} bits ({wait}), the default. Nobody is removed."
        ),
    }
}

/// "Make joining harder", "New puzzle round" and "Make easier again" for an open
/// room: the current difficulty, and each step behind a confirmation that says
/// what it does. A new epoch (with or without more bits) removes every newcomer
/// with their messages and invalidates proofs made earlier; harder is capped at
/// the highest difficulty a phone can still solve, so the new round is the control
/// that works at any difficulty. Applied through the settings-edit queue, to the
/// configuration held when it is signed: a room closed meanwhile refuses, and a
/// room already as hard as asked is left alone and says so.
#[component]
fn MakeJoiningHarderField(config: Configuration) -> Element {
    use crate::util::open_admission::{
        harder_bits, make_easier_to, make_harder_to, new_round, DEFAULT_DIFFICULTY_BITS,
        MAX_JOIN_DIFFICULTY_BITS,
    };
    let config_error = use_signal(|| None::<String>);
    let note = use_signal(|| None::<String>);
    let confirming = use_signal(|| None::<RaidQuestion>);
    let Some(current) = config
        .public_admission
        .as_ref()
        .and_then(|p| p.pow.as_ref())
        .map(|p| p.difficulty_bits)
    else {
        return rsx! {};
    };
    let next = harder_bits(current);
    let can_ease = current > DEFAULT_DIFFICULTY_BITS;
    let at_top = if current > MAX_JOIN_DIFFICULTY_BITS {
        format!("{current} bits is above the {MAX_JOIN_DIFFICULTY_BITS} this app sets")
    } else {
        format!("{current} bits is the most this app sets")
    };

    let commit = move |q: RaidQuestion| {
        let Some(owner_key) = modal_room() else {
            return;
        };
        submit_config_edit(
            owner_key,
            "Joining difficulty",
            move |c, _| {
                match q.step {
                    RaidStep::Harder => make_harder_to(c, q.bits, rand::random::<u32>),
                    RaidStep::Easier => make_easier_to(c, q.bits),
                    RaidStep::NewRound => new_round(c, rand::random::<u32>),
                }
                .map_err(str::to_string)
            },
            move |refusal| {
                // Already as hard (or as easy) as asked: another device got
                // there first. That is the result the owner wanted, so say so
                // instead of showing a failure.
                let settled = refusal
                    .as_deref()
                    .and_then(|r| raid_settled(r, q, room_difficulty(&owner_key)));
                if let Some(text) = settled {
                    crate::util::defer(move || {
                        crate::util::try_set(note, Some(text.to_string()));
                    });
                    report_edit_result(config_error, None);
                } else {
                    report_edit_result(config_error, refusal);
                }
            },
        );
    };

    let ask = move |q: RaidQuestion| {
        crate::util::defer(move || {
            crate::util::try_set(note, None);
            crate::util::try_set(confirming, Some(q));
        })
    };
    // A question the room has already passed (the difficulty changed on another
    // device) is withdrawn, with a note saying so, not left stating a false action.
    if confirming().is_some_and(|q| raid_withdrawn(q, current)) {
        crate::util::defer(move || {
            crate::util::try_set(confirming, None);
            crate::util::try_set(
                note,
                Some(format!(
                    "Joining changed meanwhile and is now {current} bits, so nothing was changed."
                )),
            );
        });
    }
    let shown = confirming().filter(|q| !raid_withdrawn(*q, current));

    rsx! {
        div { class: "mb-4",
            p { class: "block text-sm font-medium text-text-muted mb-1", "Joining difficulty" }
            p {
                "data-testid": "edit-room-join-difficulty",
                class: "text-sm text-text mb-2",
                "Newcomers solve a puzzle of {current} bits to join."
            }
            div { class: "flex flex-wrap gap-2",
                if let Some(next) = next {
                    button {
                        "data-testid": "edit-room-make-harder-button",
                        r#type: "button",
                        class: "px-3 py-1.5 rounded-lg text-sm font-semibold border border-border-hover text-text hover:bg-surface",
                        onclick: move |_| ask(RaidQuestion { step: RaidStep::Harder, bits: next }),
                        "Make joining harder ({current} to {next} bits)"
                    }
                } else {
                    p {
                        "data-testid": "edit-room-join-at-top",
                        class: "text-xs text-text-muted",
                        "{at_top}: harder puzzles lock phones out. A new puzzle round still removes the newcomers and stockpiled proofs."
                    }
                }
                button {
                    "data-testid": "edit-room-new-round-button",
                    r#type: "button",
                    class: "px-3 py-1.5 rounded-lg text-sm font-semibold border border-border-hover text-text hover:bg-surface",
                    onclick: move |_| ask(RaidQuestion { step: RaidStep::NewRound, bits: current }),
                    "New puzzle round (same {current} bits)"
                }
                if can_ease {
                    button {
                        "data-testid": "edit-room-make-easier-button",
                        r#type: "button",
                        class: "px-3 py-1.5 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface",
                        onclick: move |_| {
                            ask(RaidQuestion { step: RaidStep::Easier, bits: DEFAULT_DIFFICULTY_BITS })
                        },
                        "Make easier again ({current} to {DEFAULT_DIFFICULTY_BITS} bits)"
                    }
                }
            }
            if let Some(q) = shown {
                div {
                    "data-testid": "edit-room-raid-confirm",
                    class: "mt-2 p-3 bg-surface border border-border rounded-xl",
                    p { class: "text-sm text-text mb-2", {raid_confirmation(q, current)} }
                    div { class: "flex gap-2",
                        button {
                            "data-testid": "edit-room-raid-confirm-button",
                            class: "px-3 py-1.5 rounded-lg text-sm font-semibold bg-danger text-white",
                            onclick: move |_| {
                                crate::util::defer(move || {
                                    // Check and clear: only the question still
                                    // pending is applied, and only once, so a
                                    // double click or a stale confirm does nothing.
                                    if confirming.try_peek().ok().map(|g| *g) != Some(Some(q)) {
                                        return;
                                    }
                                    crate::util::try_set(confirming, None);
                                    commit(q);
                                });
                            },
                            match q.step {
                                RaidStep::Harder => "Make joining harder",
                                RaidStep::Easier => "Make joining easier",
                                RaidStep::NewRound => "Start a new round",
                            }
                        }
                        button {
                            "data-testid": "edit-room-raid-cancel-button",
                            class: "px-3 py-1.5 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface-hover",
                            onclick: move |_| {
                                crate::util::defer(move || { crate::util::try_set(confirming, None); });
                            },
                            "Cancel"
                        }
                    }
                }
            }
            if let Some(n) = note() {
                p { "data-testid": "edit-room-raid-note", class: "text-xs text-text-muted mt-1", "{n}" }
            }
            ConfigError { error: config_error() }
        }
    }
}

/// The "List in Discover" toggle in room details, shown only when "Anyone can
/// join" is enabled on a public room. Applies immediately without confirmation.
#[component]
fn ListInDiscoverField(config: Configuration) -> Element {
    let config_error = use_signal(|| None::<String>);
    let is_listed = config.public_admission.as_ref().is_some_and(|p| p.listed);

    let commit = move |want_listed: bool| {
        let Some(owner_key) = modal_room() else {
            return;
        };
        submit_config_edit(
            owner_key,
            "List in Discover",
            listed_edit(want_listed),
            move |refusal| {
                let refusal =
                    settle_listed_refusal(refusal, want_listed, room_listed_state(&owner_key));
                report_edit_result(config_error, refusal)
            },
        );
    };

    rsx! {
        div { class: "mb-4 pl-6",
            label { class: "flex items-center gap-3 cursor-pointer",
                input {
                    "data-testid": "edit-room-list-in-discover-checkbox",
                    r#type: "checkbox",
                    class: "w-4 h-4 rounded border-border text-accent focus:ring-accent/50",
                    checked: "{is_listed}",
                    onclick: move |evt| {
                        evt.prevent_default();
                        crate::util::defer(move || commit(!is_listed));
                    }
                }
                span { class: "text-sm font-medium text-text", "List in Discover" }
            }
            p {
                "data-testid": "edit-room-list-in-discover-note",
                class: "mt-1 text-xs text-text-muted",
                "{crate::util::open_admission::LIST_IN_DISCOVER_NOTE}"
            }
            ConfigError { error: config_error() }
        }
    }
}

/// The checkbox. The click's default (the browser flipping the box) is
/// cancelled and the box re-renders from the room's actual policy, so a
/// change that is cancelled or refused leaves it as it was.
#[component]
fn AnyoneCanJoinBox(is_on: bool, on_toggle: EventHandler<bool>) -> Element {
    rsx! {
        input {
            "data-testid": "edit-room-anyone-can-join-checkbox",
            r#type: "checkbox",
            class: "w-4 h-4 rounded border-border text-accent focus:ring-accent/50",
            checked: "{is_on}",
            onclick: move |evt| {
                evt.prevent_default();
                on_toggle.call(!is_on);
            }
        }
    }
}

#[component]
fn MaxMembersField(
    member_count: usize,
    max_members: usize,
    is_full: bool,
    is_owner: bool,
    config: Configuration,
) -> Element {
    let mut max_members_input = use_signal(|| max_members.to_string());
    let config_error = use_signal(|| None::<String>);

    let update_max_members = move |evt: Event<FormData>| {
        if !is_owner {
            return;
        }
        let new_val_str = evt.value().to_string();
        max_members_input.set(new_val_str.clone());
        crate::util::defer(move || {
            crate::util::try_set(config_error, None);
        });

        let Ok(new_max) = new_val_str.parse::<usize>() else {
            return;
        };
        // Not compared with the shown value (see NumericConfigField).
        if new_max == 0 {
            return;
        }

        info!("Updating max_members to {new_max}");

        let Some(owner_key) = modal_room() else {
            return;
        };
        submit_config_edit(
            owner_key,
            "Max members",
            move |c, _| {
                c.max_members = new_max;
                Ok(())
            },
            move |refusal| report_edit_result(config_error, refusal),
        );
    };

    rsx! {
        div { class: "mb-4",
            if is_owner {
                label {
                    r#for: "max-members-input",
                    class: "block text-sm font-medium text-text-muted mb-2",
                    "Members ({member_count}/{max_members}, plus the owner)"
                }
            } else {
                div { class: "block text-sm font-medium text-text-muted mb-2",
                    "Members ({member_count}/{max_members}, plus the owner)"
                }
            }
            if is_full {
                p { class: "text-xs text-danger mb-1",
                    "Room is full — new members will be rejected."
                }
            }
            if is_owner {
                input {
                    id: "max-members-input",
                    "data-testid": "max-members-input",
                    r#type: "number",
                    min: "1",
                    class: "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text focus:outline-none focus:border-text-muted",
                    value: "{max_members_input}",
                    // Track the live value so a re-render cannot reset the
                    // field mid-typing (freenet/river#564). This one re-renders
                    // on its `member_count` prop too, so a member joining while
                    // the owner was editing the cap was enough to wipe it.
                    oninput: move |evt: Event<FormData>| max_members_input.set(evt.value().to_string()),
                    onchange: update_max_members,
                }
                ConfigError { error: config_error() }
            }
        }
    }
}

/// `edited` (a copy of `held` with the owner's changes) as the room's next
/// configuration, ready to sign, or the reason it must not be signed: the
/// version advanced, then the normalization and check riverctl runs too
/// (`Configuration::normalize_for_signing`, `Configuration::signing_refusal`).
pub(super) fn prepare_config_for_signing(
    held: &Configuration,
    mut edited: Configuration,
    params: &ChatRoomParametersV1,
) -> Result<Configuration, String> {
    edited.configuration_version = held.configuration_version + 1;
    edited.normalize_for_signing(held, params);
    match edited.signing_refusal(params) {
        Some(reason) => Err(reason),
        None => Ok(edited),
    }
}

/// `held` with `mutate` applied, as the room's next configuration ready to
/// sign, or the reason it must not be signed; `None` when the edit changes
/// nothing, so no new version is signed for it. A refusal leaves `held` as it
/// was. Edits are mutations of the configuration the room holds when the edit
/// is signed, never a whole configuration captured earlier, so two edits in a
/// row cannot undo each other.
pub(crate) fn held_after_edit(
    held: &Configuration,
    mutate: impl FnOnce(&mut Configuration) -> Result<(), String>,
    params: &ChatRoomParametersV1,
) -> Result<Option<Configuration>, String> {
    let mut edited = held.clone();
    mutate(&mut edited)?;
    if edited == *held {
        return Ok(None);
    }
    prepare_config_for_signing(held, edited, params).map(Some)
}

/// The room the modal shows, which is where every edit made in it goes.
/// `CURRENT_ROOM` can move while the modal is open (a notification click, a
/// completed invitation), so it must never decide where a configuration is
/// signed.
pub(super) fn modal_room() -> Option<VerifyingKey> {
    EDIT_ROOM_MODAL.read().room
}

/// Shown when another device (or riverctl) published a configuration while an
/// edit was being signed and the edit could not be re-made on top of it.
///
/// A complete fix needs compare-and-set in the room contract (accept a new
/// configuration only if it names the version it replaces). Until then two
/// owner devices that sign the same version at once are settled by signature
/// digest, and this only narrows the window: it sees a change that reached
/// this device before the edit was applied. A change that reaches it after
/// (a remote close arriving once our edit is applied, at the same version)
/// can still win the tie, and nothing here tells the owner their edit was
/// dropped. Not done: noticing, when the next network state carries our
/// version with different content, needs a hook in the state-merge path.
/// Contract-level compare-and-set: freenet/river#1133.
///
/// When the re-sign finds that the SAME setting the edit changes was also
/// changed elsewhere, the edit is not re-made over it: this is reported at
/// once (see [`conflicts`]). A change to a different setting is kept, and the
/// edit is made again on top of it.
pub(super) const CHANGED_ELSEWHERE: &str =
    "This room's settings were changed elsewhere; please check and retry.";

/// Shown when the room's secret kept changing while an edit was being saved,
/// so the edit could not be sealed with a secret that stayed current.
pub(super) const SECRET_CHANGED: &str =
    "This room's secret changed while saving; please check and retry.";

/// How many times an edit is re-made on top of a configuration that arrived
/// while it was being signed.
const RESIGN_ATTEMPTS: u8 = 2;

/// Shown when a private room's name or description cannot be sealed because
/// this device does not hold the room's current secret (freenet/river#299).
pub(super) const SECRET_UNAVAILABLE: &str = "This room's secret has not reached this device yet, so the change was not made. Try again in a moment.";

/// What an edit sees of the room at the moment it is signed: whether the
/// room is private and which secrets this device holds. Name and description
/// are sealed with the secret current THEN, not the one current when the owner
/// typed, because a secret can rotate while an edit waits.
pub(super) struct EditCtx {
    is_private: bool,
    secret: Option<([u8; 32], u32)>,
    secrets: std::collections::HashMap<u32, [u8; 32]>,
}

impl EditCtx {
    fn of(room: &crate::room_data::RoomData) -> Self {
        Self {
            is_private: room.is_private(),
            secret: room.get_secret().map(|(s, v)| (*s, v)),
            secrets: room.secrets.clone(),
        }
    }

    /// Seal `plain` for the room, or refuse when a private room's secret is
    /// not held here (a private room must never publish plaintext).
    fn seal(&self, plain: &str) -> Result<river_core::room_state::privacy::SealedBytes, String> {
        let secret = self.secret.as_ref().map(|(s, v)| (s, *v));
        seal_for_room(self.is_private, secret, plain.as_bytes().to_vec())
            .ok_or_else(|| SECRET_UNAVAILABLE.to_string())
    }

    /// Whether this device can read `sealed`.
    fn can_read(&self, sealed: &river_core::room_state::privacy::SealedBytes) -> bool {
        crate::util::ecies::unseal_bytes_with_secrets(sealed, &self.secrets).is_ok()
    }

    /// A sealed field as the owner sees it, for no-op comparison.
    fn shown(&self, sealed: &river_core::room_state::privacy::SealedBytes) -> String {
        unseal_text_or_placeholder(sealed, &self.secrets)
    }
}

/// A change to the room's configuration, made on whatever the room holds when
/// it is signed.
type Mutation = std::rc::Rc<dyn Fn(&mut Configuration, &EditCtx) -> Result<(), String>>;

/// Whether `text` is exactly what a field shows in place of a sealed value this
/// device cannot decrypt (`SealedBytes::to_string_lossy`:
/// `[Encrypted: <n> bytes, v<m>]`). Never to be saved as a name or a description:
/// if the secret arrived before it was signed, it would be sealed and published
/// as the room's real text.
pub(super) fn looks_like_undecryptable_placeholder(text: &str) -> bool {
    let Some(inner) = text
        .strip_prefix("[Encrypted: ")
        .and_then(|t| t.strip_suffix(']'))
    else {
        return false;
    };
    let Some((len, version)) = inner.split_once(" bytes, v") else {
        return false;
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    digits(len) && digits(version)
}

/// Said when an edit would save that placeholder text as a value.
pub(super) const PLACEHOLDER_NOT_SAVED: &str = "That is the placeholder shown for text this device cannot read yet, so it was not saved. Type the text you want.";

/// Set the room name (sealed at signing time).
pub(super) fn set_name(
    name: String,
) -> impl Fn(&mut Configuration, &EditCtx) -> Result<(), String> {
    move |c, ctx| {
        if looks_like_undecryptable_placeholder(&name) {
            return Err(PLACEHOLDER_NOT_SAVED.to_string());
        }
        if ctx.shown(&c.display.name) != name {
            c.display.name = ctx.seal(&name)?;
        }
        Ok(())
    }
}

/// Set the room description (sealed at signing time); empty clears it.
pub(super) fn set_description(
    text: String,
) -> impl Fn(&mut Configuration, &EditCtx) -> Result<(), String> {
    move |c, ctx| {
        if looks_like_undecryptable_placeholder(&text) {
            return Err(PLACEHOLDER_NOT_SAVED.to_string());
        }
        let current = c
            .display
            .description
            .as_ref()
            .map(|d| ctx.shown(d))
            .unwrap_or_default();
        if current != text {
            c.display.description = if text.is_empty() {
                None
            } else {
                Some(ctx.seal(&text)?)
            };
        }
        Ok(())
    }
}

/// Which settings differ between two configurations (version excluded). Every
/// field is named in the destructuring, so adding one to `Configuration`
/// fails to compile here until it is listed. Sealed fields are compared as the
/// owner sees them: each seal is fresh ciphertext, so the same text sealed
/// twice would otherwise always differ.
fn changed_fields(a: &Configuration, b: &Configuration, ctx: &EditCtx) -> Vec<&'static str> {
    let Configuration {
        owner_member_id: _,
        configuration_version: _,
        privacy_mode: _,
        display: _,
        max_recent_messages: _,
        max_user_bans: _,
        max_message_size: _,
        max_nickname_size: _,
        max_members: _,
        max_room_name: _,
        max_room_description: _,
        max_direct_messages: _,
        public_admission: _,
    } = a;
    let mut changed = Vec::new();
    macro_rules! differ {
        ($($name:ident),* $(,)?) => {
            $( if a.$name != b.$name { changed.push(stringify!($name)); } )*
        };
    }
    differ!(
        owner_member_id,
        privacy_mode,
        max_recent_messages,
        max_user_bans,
        max_message_size,
        max_nickname_size,
        max_members,
        max_room_name,
        max_room_description,
        max_direct_messages,
        public_admission,
    );
    // Readable on both sides: compare the text. Otherwise the placeholders
    // would make two different unreadable values (same length and version)
    // look equal, so compare the sealed bytes.
    let sealed_differ = |x: &river_core::room_state::privacy::SealedBytes,
                         y: &river_core::room_state::privacy::SealedBytes| {
        if ctx.can_read(x) && ctx.can_read(y) {
            ctx.shown(x) != ctx.shown(y)
        } else {
            x != y
        }
    };
    if sealed_differ(&a.display.name, &b.display.name) {
        changed.push("display.name");
    }
    let description_differs = match (&a.display.description, &b.display.description) {
        (None, None) => false,
        (Some(x), Some(y)) => sealed_differ(x, y),
        _ => true,
    };
    if description_differs {
        changed.push("display.description");
    }
    changed
}

/// Whether the edit that turned `base` into `ours` set a setting that `held`
/// (what the room holds now) also changed from `base`, to something else than
/// `ours` sets. A setting another device changed to the same value is no
/// conflict.
fn conflicts(
    base: &Configuration,
    ours: &Configuration,
    held: &Configuration,
    ctx: &EditCtx,
) -> bool {
    let theirs = changed_fields(base, held, ctx);
    let differs_from_ours = changed_fields(ours, held, ctx);
    changed_fields(base, ours, ctx)
        .iter()
        .any(|f| theirs.contains(f) && differs_from_ours.contains(f))
}

struct PendingEdit {
    owner_key: VerifyingKey,
    what: &'static str,
    mutate: Mutation,
    done: Box<dyn FnOnce(Option<String>)>,
}

/// Drop the edits still waiting for `room` (the owner left it). The one being
/// signed finishes; its result is applied to nothing.
pub(super) fn drop_queued_edits(room: &VerifyingKey) {
    EDIT_QUEUE.with(|q| q.borrow_mut().retain(|e| e.owner_key != *room));
}

thread_local! {
    static EDIT_QUEUE: std::cell::RefCell<std::collections::VecDeque<PendingEdit>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    /// True from the moment an edit is taken from the queue until its result is
    /// applied, so only one edit is ever being signed (for any room: the queue
    /// is global). It MUST be cleared on every exit of `run_next_edit` and
    /// `sign_and_apply` (each one runs `done` and the next edit), or edits
    /// would queue forever. Signing cannot hang: the delegate round trip is
    /// bounded at 10 s and then falls back to the local key
    /// (`chat_delegate.rs`, `await_delegate_response_outcome`).
    static EDIT_IN_FLIGHT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Queue a change to the room's configuration. Edits are signed one at a
/// time, each against the configuration the room holds once the one before
/// has been applied. `done` gets the refusal, if any, once the edit has been
/// signed and applied (or refused). It may run after the dialog that asked
/// has closed, so it must only write signals through `crate::util::try_set`.
///
/// Returns the reason when this edit was refused right away (it was the one
/// being signed, and could not be signed).
pub(super) fn submit_config_edit(
    owner_key: VerifyingKey,
    what: &'static str,
    mutate: impl Fn(&mut Configuration, &EditCtx) -> Result<(), String> + 'static,
    done: impl FnOnce(Option<String>) + 'static,
) -> Option<String> {
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    crate::test_hooks::note_config_edit_submitted();
    EDIT_QUEUE.with(|q| {
        q.borrow_mut().push_back(PendingEdit {
            owner_key,
            what,
            mutate: std::rc::Rc::new(mutate),
            done: Box::new(done),
        })
    });
    if EDIT_IN_FLIGHT.with(|f| f.get()) {
        return None;
    }
    run_next_edit()
}

/// Sign the next queued edit, if any. Returns the refusal of the first edit
/// taken if it could not be signed.
fn run_next_edit() -> Option<String> {
    let mut first_refusal = None;
    let mut first = true;
    loop {
        let Some(edit) = EDIT_QUEUE.with(|q| q.borrow_mut().pop_front()) else {
            EDIT_IN_FLIGHT.with(|f| f.set(false));
            return first_refusal;
        };
        EDIT_IN_FLIGHT.with(|f| f.set(true));
        let PendingEdit {
            owner_key,
            what,
            mutate,
            done,
        } = edit;
        match prepare_signing_job(owner_key, what, mutate, RESIGN_ATTEMPTS) {
            Ok(Some(job)) => {
                sign_and_apply(job, done);
                return first_refusal;
            }
            Ok(None) => done(None),
            Err(reason) => {
                if first {
                    first_refusal = Some(reason.clone());
                }
                done(Some(reason));
            }
        }
        first = false;
    }
}

struct SigningJob {
    owner_key: VerifyingKey,
    what: &'static str,
    mutate: Mutation,
    attempts_left: u8,
    room_key: river_core::chat_delegate::RoomKey,
    self_sk: ed25519_dalek::SigningKey,
    /// The room as it was when the edit was prepared: the parent for the delta
    /// and the base the edit was made on.
    room_state: river_core::room_state::ChatRoomStateV1,
    /// The room secret version the sealed fields were sealed with, `None` for a
    /// public room. A rotation while the edit is being signed leaves the edit
    /// sealed under the old secret, so it is made again (see [`apply_to_room`]).
    secret_version: Option<u32>,
    /// Whether the edit seals anything (a name or description change). An edit
    /// that seals nothing does not care that the secret rotated.
    seals: bool,
    new_config: Configuration,
}

fn prepare_signing_job(
    owner_key: VerifyingKey,
    what: &'static str,
    mutate: Mutation,
    attempts_left: u8,
) -> Result<Option<SigningJob>, String> {
    ROOMS.with(|rooms| {
        prepare_for(
            rooms.map.get(&owner_key),
            owner_key,
            what,
            mutate,
            attempts_left,
        )
    })
}

/// [`prepare_signing_job`] against a given room (`None`: the room is gone).
fn prepare_for(
    room: Option<&crate::room_data::RoomData>,
    owner_key: VerifyingKey,
    what: &'static str,
    mutate: Mutation,
    attempts_left: u8,
) -> Result<Option<SigningJob>, String> {
    let Some(room) = room else {
        // The owner left the room, or a merge removed it: nothing to edit.
        return Ok(None);
    };
    let Some(self_sk) = room.signing_key().cloned() else {
        // Backstop only: every caller is reachable only through the key-gated
        // `user_can_edit`, so a key-less owner never gets an enabled field;
        // the modal explains the refusal up front instead (R4).
        warn!("Cannot update {what}: local signing key unavailable");
        return Err(
            "This device does not hold the key for this room, so it cannot change it.".into(),
        );
    };
    let room_state = room.room_state.clone();
    let ctx = EditCtx::of(room);
    let Some(new_config) = held_after_edit(
        &room_state.configuration.configuration,
        |c| mutate(c, &ctx),
        &ChatRoomParametersV1 { owner: owner_key },
    )
    .inspect_err(|reason| error!("Not updating {what}: {reason}"))?
    else {
        // Already what the owner asked for (a duplicate edit, or the same
        // change made elsewhere): nothing to sign.
        return Ok(None);
    };
    Ok(Some(SigningJob {
        owner_key,
        what,
        mutate,
        attempts_left,
        room_key: room.room_key(),
        self_sk,
        room_state,
        secret_version: ctx.secret.map(|(_, v)| v),
        seals: new_config.display != room.room_state.configuration.configuration.display,
        new_config,
    }))
}

/// What happened when a signed configuration met the room's state.
enum ApplyOutcome {
    Applied,
    /// The room is gone (left, or removed by a merge): nothing to do.
    Gone,
    /// The room's configuration moved on, or its secret rotated, while this one
    /// was being signed. `conflict`: the same setting was changed elsewhere to
    /// something else than this edit sets. `secret_only`: only the secret
    /// rotated; the configuration is as it was.
    Stale {
        conflict: bool,
        secret_only: bool,
    },
    Failed,
}

/// Apply the signed `signed` (made from `job`) to the room as it is now.
fn apply_to_room(
    room: Option<&mut crate::room_data::RoomData>,
    job: &SigningJob,
    signed: AuthorizedConfigurationV1,
) -> ApplyOutcome {
    let Some(room_data) = room else {
        return ApplyOutcome::Gone;
    };
    let base = &job.room_state.configuration.configuration;
    let secret_now = room_data.get_secret().map(|(_, v)| v);
    // Moved on while signing: another device or riverctl published a
    // configuration (compare the content, not just the version: a same-version
    // change must not be overwritten), or the room's secret rotated, which would
    // leave a sealed field under the old secret that a just-banned member holds.
    let config_moved = room_data.room_state.configuration.configuration != *base;
    let secret_moved = job.seals && secret_now != job.secret_version;
    if config_moved || secret_moved {
        let ctx = EditCtx::of(room_data);
        let held = &room_data.room_state.configuration.configuration;
        return ApplyOutcome::Stale {
            conflict: conflicts(base, &job.new_config, held, &ctx),
            secret_only: !config_moved,
        };
    }
    let delta = ChatRoomStateV1Delta {
        configuration: Some(signed),
        ..Default::default()
    };
    match ComposableState::apply_delta(
        &mut room_data.room_state,
        &job.room_state,
        &ChatRoomParametersV1 {
            owner: job.owner_key,
        },
        &Some(delta),
    ) {
        Ok(_) => {
            info!("{} updated successfully", job.what);
            // #310: re-derive private edits/reactions after the public-only rebuild.
            room_data.rebuild_private_actions_state();
            ApplyOutcome::Applied
        }
        Err(e) => {
            error!("Failed to apply {} delta: {:?}", job.what, e);
            ApplyOutcome::Failed
        }
    }
}

/// What follows an edit's result: report it (`done`), make the edit again, and
/// go on to the next queued edit. Every path ends in `done` and then either a
/// new signing or `run_next_edit`, so the queue cannot stall.
fn conclude(job: SigningJob, outcome: ApplyOutcome, done: Box<dyn FnOnce(Option<String>)>) {
    let what = job.what;
    match outcome {
        ApplyOutcome::Applied => {
            crate::components::app::mark_needs_sync(job.owner_key);
            done(None);
            run_next_edit();
        }
        ApplyOutcome::Gone => {
            done(None);
            run_next_edit();
        }
        ApplyOutcome::Stale {
            conflict: false, ..
        } if job.attempts_left > 0 => {
            // Re-make the edit on what the room holds now (and re-seal it with
            // the secret it holds now).
            match prepare_signing_job(
                job.owner_key,
                what,
                job.mutate.clone(),
                job.attempts_left - 1,
            ) {
                Ok(Some(next)) => sign_and_apply(next, done),
                Ok(None) => {
                    done(None);
                    run_next_edit();
                }
                Err(reason) => {
                    done(Some(reason));
                    run_next_edit();
                }
            }
        }
        ApplyOutcome::Stale {
            conflict,
            secret_only,
        } => {
            // Out of attempts, or the same setting was changed elsewhere to
            // something else: never overwrite it.
            let message = if !conflict && secret_only {
                SECRET_CHANGED
            } else {
                CHANGED_ELSEWHERE
            };
            done(Some(message.to_string()));
            run_next_edit();
        }
        ApplyOutcome::Failed => {
            done(Some(format!("Could not save {what}.")));
            run_next_edit();
        }
    }
}

fn sign_and_apply(job: SigningJob, done: Box<dyn FnOnce(Option<String>)>) {
    spawn_local(async move {
        #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
        crate::test_hooks::config_sign_gate().await;
        let what = job.what;
        let mut config_bytes = Vec::new();
        if let Err(e) = ciborium::ser::into_writer(&job.new_config, &mut config_bytes) {
            error!("Failed to serialize {what} config for signing: {:?}", e);
            crate::util::defer(move || {
                done(Some(format!("Could not save {what}.")));
                run_next_edit();
            });
            return;
        }
        let signature =
            crate::signing::sign_config_with_fallback(job.room_key, config_bytes, &job.self_sk)
                .await;
        let signed = AuthorizedConfigurationV1::with_signature(job.new_config.clone(), signature);
        crate::util::defer(move || {
            let outcome = ROOMS
                .with_mut(|rooms| apply_to_room(rooms.map.get_mut(&job.owner_key), &job, signed));
            conclude(job, outcome, done);
        });
    });
}

/// Show the outcome of an edit under its field. The field may be gone (the
/// dialog closed while the edit was being signed): then a refusal is shown in a
/// toast instead, and nothing is written to the dead signal.
pub(super) fn report_edit_result(config_error: Signal<Option<String>>, refusal: Option<String>) {
    crate::util::defer(move || report_edit_result_now(config_error, refusal));
}

/// [`report_edit_result`] from inside `defer`.
pub(super) fn report_edit_result_now(
    config_error: Signal<Option<String>>,
    refusal: Option<String>,
) {
    if !crate::util::try_set(config_error, refusal.clone()) {
        if let Some(reason) = refusal {
            crate::components::toast::show_toast(reason, None);
        }
    }
}

/// The refusal from [`submit_config_edit`], under the field that
/// caused it.
#[component]
pub(super) fn ConfigError(error: Option<String>) -> Element {
    rsx! {
        if let Some(e) = error {
            p { "data-testid": "config-error", class: "text-xs text-danger mt-1", "{e}" }
        }
    }
}

/// "Copy short link" (freenet/river#973), a secondary action under the full
/// public link. It appears only once a bounded lookup (one GET, no retry)
/// has found the room's resolver entry and verified it (a late answer still counts); otherwise nothing is
/// shown. The full link above stays the default share link.
#[component]
fn ShortLinkCopy(owner_vk: VerifyingKey) -> Element {
    crate::util::signal_guard::anchor();
    // Re-render when the connection changes, and ask again then: the check is
    // not sent (or stamped) while the socket is down. It is idempotent, so a
    // call on every render is cheap, and it follows `owner_vk` if the prop changes.
    let _connection = crate::components::app::SYNC_STATUS
        .try_read()
        .map(|s| s.clone());
    crate::short_resolve::request_check(owner_vk);
    let published = match crate::short_resolve::PUBLISHED.try_read() {
        Ok(p) => p.contains(&owner_vk),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            false
        }
    };
    if !published {
        return rsx! {};
    }
    let link = crate::short_resolve::short_link(&owner_vk);
    rsx! {
        div { class: "mt-2 flex items-center gap-2", "data-testid": "room-short-link",
            span {
                "data-testid": "room-short-link-text",
                class: "flex-1 min-w-0 px-3 py-2 bg-surface border border-border rounded-xl text-text-muted text-[13px] font-mono break-all select-text",
                "{link}"
            }
            CopyButton {
                value: link.clone(),
                testid: "room-short-link-copy-button",
                label: "Copy short link",
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_raid_confirmation_states_the_bits_the_wait_and_the_removal() {
        let harder = raid_confirmation(
            RaidQuestion {
                step: RaidStep::Harder,
                bits: 24,
            },
            22,
        );
        assert!(
            harder
                .starts_with("Joining goes from 22 to 24 bits (usually under a minute on a phone"),
            "{harder}"
        );
        assert!(
            harder.contains("removed from the room now, together with their messages"),
            "{harder}"
        );
        assert!(harder.contains("about once in 2^24"), "{harder}");
        let round = raid_confirmation(
            RaidQuestion {
                step: RaidStep::NewRound,
                bits: 32,
            },
            32,
        );
        assert!(
            round.starts_with("The puzzle starts over at 32 bits ("),
            "{round}"
        );
        assert!(round.contains("can take a long time on phones"), "{round}");
        assert!(!round.contains("minutes"), "{round}");
        assert!(round.contains("together with their messages"), "{round}");
        let easier = raid_confirmation(
            RaidQuestion {
                step: RaidStep::Easier,
                bits: 20,
            },
            24,
        );
        assert!(
            easier.starts_with("Joining goes from 24 back to 20 bits ("),
            "{easier}"
        );
        assert!(easier.ends_with("Nobody is removed."), "{easier}");
    }

    #[test]
    fn a_question_the_room_has_passed_is_withdrawn() {
        let q = |step, bits| RaidQuestion { step, bits };
        assert!(raid_withdrawn(q(RaidStep::Harder, 22), 24)); // made harder elsewhere
        assert!(raid_withdrawn(q(RaidStep::Harder, 22), 22));
        assert!(!raid_withdrawn(q(RaidStep::Harder, 22), 20));
        assert!(raid_withdrawn(q(RaidStep::Easier, 20), 20));
        assert!(!raid_withdrawn(q(RaidStep::Easier, 20), 24));
        assert!(raid_withdrawn(q(RaidStep::NewRound, 22), 24)); // asked at 22, now 24
        assert!(!raid_withdrawn(q(RaidStep::NewRound, 22), 22));
    }

    #[test]
    fn a_conflict_settles_only_when_the_room_is_already_as_asked() {
        use crate::util::open_admission::{ALREADY_EASY, ALREADY_THERE};
        let q = |step, bits| RaidQuestion { step, bits };
        let harder = q(RaidStep::Harder, 22);
        assert_eq!(
            raid_settled(CHANGED_ELSEWHERE, harder, Some(24)),
            Some(ALREADY_THERE)
        );
        assert_eq!(
            raid_settled(CHANGED_ELSEWHERE, harder, Some(22)),
            Some(ALREADY_THERE)
        );
        assert_eq!(
            raid_settled(CHANGED_ELSEWHERE, harder, Some(20)),
            None,
            "not that hard yet"
        );
        assert_eq!(
            raid_settled(CHANGED_ELSEWHERE, harder, None),
            None,
            "room unreadable"
        );
        let easier = q(RaidStep::Easier, 20);
        assert_eq!(
            raid_settled(CHANGED_ELSEWHERE, easier, Some(20)),
            Some(ALREADY_EASY)
        );
        assert_eq!(raid_settled(CHANGED_ELSEWHERE, easier, Some(24)), None);
        assert_eq!(
            raid_settled(CHANGED_ELSEWHERE, q(RaidStep::NewRound, 22), Some(22)),
            None
        );
        assert_eq!(
            raid_settled(ALREADY_THERE, harder, None),
            Some(ALREADY_THERE)
        );
        assert_eq!(raid_settled("something else", harder, Some(24)), None);
    }

    /// Confirming applies the question asked (check and clear), and the edit it
    /// queues carries the bits captured at click time, never recomputed.
    #[test]
    fn the_raid_confirm_is_check_and_clear_and_carries_the_clicked_bits() {
        let src = include_str!("edit_room_modal.rs");
        let body = src
            .split("fn MakeJoiningHarderField")
            .nth(1)
            .and_then(|r| r.split("/// The checkbox. The click's default").next())
            .expect("the component");
        let squashed: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            squashed.contains(
                "if confirming.try_peek().ok().map(|g| *g) != Some(Some(q)) { return; } crate::util::try_set(confirming, None); commit(q);"
            ),
            "the confirm must check the question is still pending, clear it, then apply it"
        );
        assert!(
            squashed.contains("RaidStep::Harder => make_harder_to(c, q.bits, rand::random::<u32>)"),
            "harder applies the bits asked for"
        );
    }
    use crate::room_data::test_minimal_room_data;
    use ed25519_dalek::SigningKey;

    /// The local identity `test_minimal_room_data` installs.
    fn local_sk() -> SigningKey {
        SigningKey::from_bytes(&[1u8; 32])
    }

    /// The room owner AND holding the private half: every room a shipped River
    /// has ever written.
    fn owner_holding_key() -> (RoomData, VerifyingKey) {
        let owner_vk = local_sk().verifying_key();
        (test_minimal_room_data(owner_vk), owner_vk)
    }

    /// The room owner, but this device no longer holds the private half — the
    /// tolerant-reader case the whole `Option<SigningKey>` change exists for.
    fn owner_without_key() -> (RoomData, VerifyingKey) {
        let (mut room, owner_vk) = owner_holding_key();
        room.self_sk = None;
        room.self_vk = Some(owner_vk);
        (room, owner_vk)
    }

    /// An ordinary member, holding their own key, in someone else's room.
    fn non_owner_holding_key() -> (RoomData, VerifyingKey) {
        let owner_vk = SigningKey::from_bytes(&[7u8; 32]).verifying_key();
        (test_minimal_room_data(owner_vk), owner_vk)
    }

    /// A room blob with no local identity at all.
    fn unknown_identity() -> (RoomData, VerifyingKey) {
        let (mut room, owner_vk) = owner_holding_key();
        room.self_sk = None;
        room.self_vk = None;
        (room, owner_vk)
    }

    /// The property the R4 fix exists for: a key-less owner still OWNS the room
    /// (so the leave warning and the secret row are correct) but must not be
    /// offered any editing affordance, because every config edit is signed.
    #[test]
    fn a_key_less_owner_is_the_owner_but_cannot_edit() {
        let (room, owner_vk) = owner_without_key();
        let gate = OwnerEditGate::for_room(&room, &owner_vk);
        assert!(
            gate.is_owner,
            "ownership is a property of the PUBLIC key, so a key-less owner is \
             still the owner — the leave warning and the owner-only secret row \
             depend on this"
        );
        assert!(
            !gate.can_edit,
            "a key-less owner MUST NOT be offered editing affordances: the save \
             path cannot sign, so it would bail with only a log line (R4)"
        );
    }

    /// The other half of the conjunction: holding a key is not ownership.
    #[test]
    fn a_non_owner_holding_a_key_cannot_edit() {
        let (room, owner_vk) = non_owner_holding_key();
        let gate = OwnerEditGate::for_room(&room, &owner_vk);
        assert!(room.signing_key().is_some(), "fixture must hold a key");
        assert!(!gate.is_owner);
        assert!(
            !gate.can_edit,
            "holding a signing key for one's own membership is not ownership"
        );
    }

    #[test]
    fn an_owner_holding_the_key_can_edit() {
        let (room, owner_vk) = owner_holding_key();
        let gate = OwnerEditGate::for_room(&room, &owner_vk);
        assert!(gate.is_owner);
        assert!(gate.can_edit);
    }

    #[test]
    fn an_unknown_local_identity_is_neither_owner_nor_editor() {
        let (room, owner_vk) = unknown_identity();
        let gate = OwnerEditGate::for_room(&room, &owner_vk);
        assert_eq!(gate, OwnerEditGate::DENIED);
    }

    /// The "no behaviour change for existing users" property, and the one that
    /// matters most: whenever the private half IS held, `can_edit` is exactly
    /// `is_owner`. Every room written by a shipped River is in this case, so
    /// splitting the gates changed nothing for anyone in the field.
    #[test]
    fn can_edit_equals_is_owner_whenever_the_key_is_held() {
        for (label, (room, room_vk)) in [
            ("owner", owner_holding_key()),
            ("non-owner", non_owner_holding_key()),
        ] {
            assert!(
                room.signing_key().is_some(),
                "{label}: fixture must hold the private half"
            );
            let gate = OwnerEditGate::for_room(&room, &room_vk);
            assert_eq!(
                gate.can_edit, gate.is_owner,
                "{label}: with the key held, the editing gate must be exactly \
                 the ownership gate — otherwise the R4 split changed behaviour \
                 for existing users"
            );
        }
    }

    /// `is_self_owner()` is what the secret row used before the split; the gate
    /// must keep agreeing with it, or the row's visibility silently changes.
    #[test]
    fn is_owner_agrees_with_room_data_is_self_owner() {
        for (room, _) in [
            owner_holding_key(),
            owner_without_key(),
            non_owner_holding_key(),
            unknown_identity(),
        ] {
            let gate = OwnerEditGate::for_room(&room, &room.owner_vk);
            assert_eq!(gate.is_owner, room.is_self_owner());
        }
    }

    /// The pure gate above cannot see whether the RENDER still consults it, so
    /// pin the call sites and the two key-less-owner surfaces by source scrape.
    /// Needles are assembled at runtime and the test module is sliced off, so
    /// this test's own text cannot satisfy any of them.
    #[test]
    fn the_render_gates_editing_affordances_on_can_edit() {
        let full = include_str!("edit_room_modal.rs");
        let src = full
            .split(&format!("{} {} {{", "mod", "tests"))
            .next()
            .expect("edit_room_modal.rs must have production code before its test module");
        assert!(
            src.len() < full.len(),
            "positive control: the test module must have been sliced off — if \
             the slice marker drifts, every needle below would be matchable by \
             this test's own source"
        );
        // Whitespace-insensitive so rustfmt cannot disarm the pin.
        let squashed: String = src.chars().filter(|c| !c.is_whitespace()).collect();

        // Positive controls: the anchors these needles hang off must exist, so
        // a rename/restructure fails loudly instead of matching nothing.
        for control in [
            format!("fn{}()", "EditRoomModal"),
            format!("{}::{}", "OwnerEditGate", "for_room"),
            format!("let{}=use_memo", "user_can_edit"),
            format!("let{}=use_memo", "user_is_owner"),
        ] {
            assert!(
                squashed.contains(&control),
                "positive control {control:?} missing — this pin is scraping \
                 something other than the code it means to pin"
            );
        }

        // Both gates must come from the one decision function.
        assert!(
            squashed.contains(&format!("{}.read().{}", "edit_gate", "can_edit"))
                && squashed.contains(&format!("{}.read().{}", "edit_gate", "is_owner")),
            "`user_is_owner` and `user_can_edit` must both derive from the \
             single `OwnerEditGate` decision, so they cannot drift apart"
        );

        // Every editing affordance is gated on the key-aware memo. There are
        // five sites: the notice, the name field, the description field, the
        // member-capacity field, and the numeric-config block.
        let editing_needle = format!("*{}.read()", "user_can_edit");
        assert!(
            squashed.matches(&editing_needle).count() >= 5,
            "every editing affordance must be gated on `user_can_edit`, not on \
             `user_is_owner` (R4)"
        );
        let reverted = format!("{}:*{}.read()", "is_owner", "user_is_owner");
        assert!(
            !squashed.contains(&reverted),
            "an editing affordance is gated on the PUBLIC half again — that is \
             exactly the R4 regression (a key-less owner offered a control \
             whose save bails with only a log line)"
        );

        // The key-less owner gets told why, rather than an unexplainedly
        // read-only modal.
        assert!(
            squashed.contains(&format!("{}-{}-{}", "edit-room", "no-key", "notice")),
            "the key-less-owner notice must exist"
        );
        assert!(
            squashed.contains(&format!(
                "*{}.read()&&!*{}.read()",
                "user_is_owner", "user_can_edit"
            )),
            "the notice must render exactly for an owner who cannot edit"
        );

        // The Rotate button stays visible for a key-less owner (the row has no
        // error surface of its own) but must be disabled and explain itself.
        assert!(
            squashed.contains(&format!("{}:!{}", "disabled", "can_rotate")),
            "the Rotate button must be disabled when the key is not held"
        );
        assert!(
            squashed.contains(&format!("let{}={}.{}", "can_rotate", "gate", "can_edit")),
            "Rotate must use the same key-aware gate as the rest of the modal"
        );
        assert!(
            squashed.contains(&format!("{}:\"{{{}}}\"", "title", "rotate_title")),
            "the disabled Rotate button must carry the explanatory title"
        );
    }
}

#[cfg(test)]
mod config_signing_tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    /// The owner's next configuration is the held one's version plus one,
    /// normalized (a held nickname limit over the ceiling the edit leaves
    /// alone is lowered to it), and refused with the reason when the edit
    /// itself is invalid.
    #[test]
    fn a_config_edit_is_prepared_as_riverctl_prepares_it() {
        let owner = SigningKey::from_bytes(&[71u8; 32]).verifying_key();
        let params = ChatRoomParametersV1 { owner };
        let ceiling = river_core::room_state::member_info::NICKNAME_CEILING;
        let held = Configuration {
            owner_member_id: owner.into(),
            configuration_version: 4,
            max_nickname_size: ceiling + 5,
            ..Default::default()
        };
        let mut edited = held.clone();
        edited.max_members = 7;
        let ready = prepare_config_for_signing(&held, edited, &params).expect("signable");
        assert_eq!(ready.configuration_version, 5);
        assert_eq!(ready.max_members, 7);
        assert_eq!(ready.max_nickname_size, ceiling);
        let mut zero = held.clone();
        zero.max_user_bans = 0;
        assert!(prepare_config_for_signing(&held, zero, &params)
            .unwrap_err()
            .contains("max_user_bans"));
    }

    fn owned() -> (Configuration, ChatRoomParametersV1) {
        let owner = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        (
            Configuration {
                owner_member_id: owner.into(),
                ..Configuration::default()
            },
            ChatRoomParametersV1 { owner },
        )
    }

    /// An edit is a mutation of the held configuration: the next one sees the
    /// first, so a field edit followed by another keeps both.
    #[test]
    fn a_second_edit_is_made_on_top_of_the_first() {
        let (held, params) = owned();
        let first = held_after_edit(
            &held,
            |c| {
                c.max_message_size = 1234;
                Ok(())
            },
            &params,
        )
        .unwrap()
        .unwrap();
        let second = held_after_edit(
            &first,
            |c| {
                c.max_nickname_size = 77;
                Ok(())
            },
            &params,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (second.max_message_size, second.max_nickname_size),
            (1234, 77)
        );
        assert_eq!(second.configuration_version, held.configuration_version + 2);
    }

    /// A refused edit says why: an invalid value, or a mutation that refuses.
    /// (That the room's real configuration is left alone is checked in the
    /// browser: `room-settings-edits.spec.ts`, "a refused edit".)
    #[test]
    fn a_refused_edit_is_an_error() {
        let (held, params) = owned();
        let invalid = held_after_edit(
            &held,
            |c| {
                c.max_user_bans = 0;
                Ok(())
            },
            &params,
        );
        assert!(invalid.unwrap_err().contains("max_user_bans"));
        let refused = held_after_edit(&held, |_| Err("no".to_string()), &params);
        assert_eq!(refused, Err("no".to_string()));
    }

    fn ctx(is_private: bool, version: u32) -> EditCtx {
        EditCtx {
            is_private,
            secret: is_private.then_some(([version as u8 + 1; 32], version)),
            secrets: std::collections::HashMap::new(),
        }
    }

    fn sealed_version(c: &Configuration) -> Option<u32> {
        match &c.display.name {
            river_core::room_state::privacy::SealedBytes::Private { secret_version, .. } => {
                Some(*secret_version)
            }
            _ => None,
        }
    }

    /// A name is sealed with the secret held when it is SIGNED: the same queued
    /// edit, applied after the room's secret rotated, uses the new version.
    #[test]
    fn a_private_name_is_sealed_with_the_secret_current_at_signing() {
        let (held, _) = owned();
        let edit = set_name("New name".to_string());
        let mut before_rotation = held.clone();
        edit(&mut before_rotation, &ctx(true, 0)).unwrap();
        let mut after_rotation = held.clone();
        edit(&mut after_rotation, &ctx(true, 1)).unwrap();
        assert_eq!(sealed_version(&before_rotation), Some(0));
        assert_eq!(sealed_version(&after_rotation), Some(1));
    }

    /// A private room never publishes plaintext: without its secret the edit
    /// is refused with the retry message, for the name and the description.
    #[test]
    fn a_private_edit_without_the_secret_is_refused() {
        let (mut held, _) = owned();
        let mut none = ctx(true, 0);
        none.secret = None;
        assert_eq!(
            set_name("x".to_string())(&mut held, &none),
            Err(SECRET_UNAVAILABLE.to_string())
        );
        assert_eq!(
            set_description("x".to_string())(&mut held, &none),
            Err(SECRET_UNAVAILABLE.to_string())
        );
        // Clearing the description leaks nothing, so it needs no secret.
        assert_eq!(set_description(String::new())(&mut held, &none), Ok(()));
    }

    /// Setting a public name or description to what it already is changes nothing.
    #[test]
    fn setting_the_same_text_is_a_no_op() {
        let (held, params) = owned();
        let c = ctx(false, 0);
        let named = held_after_edit(&held, |c2| set_name("Same".into())(c2, &c), &params)
            .unwrap()
            .unwrap();
        assert_eq!(
            held_after_edit(&named, |c2| set_name("Same".into())(c2, &c), &params),
            Ok(None)
        );
        let described = held_after_edit(&named, |c2| set_description("D".into())(c2, &c), &params)
            .unwrap()
            .unwrap();
        assert_eq!(
            held_after_edit(
                &described,
                |c2| set_description("D".into())(c2, &c),
                &params
            ),
            Ok(None)
        );
    }

    /// The same setting changed elsewhere is a conflict, a different one is not,
    /// and the same setting changed to the same value is not either.
    #[test]
    fn a_conflict_is_the_same_setting_changed_elsewhere_to_something_else() {
        let (base, _) = owned();
        let c = ctx(false, 0);
        let mut ours = base.clone();
        ours.max_recent_messages = 160;
        let mut other_setting = base.clone();
        other_setting.max_nickname_size += 1;
        let mut same_setting = base.clone();
        same_setting.max_recent_messages = 99;
        let mut same_value = base.clone();
        same_value.max_recent_messages = 160;
        assert!(!conflicts(&base, &ours, &other_setting, &c));
        assert!(conflicts(&base, &ours, &same_setting, &c));
        assert!(!conflicts(&base, &ours, &same_value, &c));
        // Content changed at the SAME version is seen too.
        let mut same_version = other_setting.clone();
        same_version.configuration_version = base.configuration_version;
        assert_eq!(
            changed_fields(&base, &same_version, &c),
            vec!["max_nickname_size"]
        );
    }

    /// A private name set to the same text elsewhere is no conflict, though its
    /// ciphertext differs every time it is sealed.
    #[test]
    fn sealed_fields_are_compared_as_text() {
        let (base, _) = owned();
        let mut c = ctx(true, 0);
        c.secrets.insert(0, [1u8; 32]);
        let mut ours = base.clone();
        set_name("Same".to_string())(&mut ours, &c).unwrap();
        let mut theirs = base.clone();
        set_name("Same".to_string())(&mut theirs, &c).unwrap();
        assert_ne!(ours.display.name, theirs.display.name, "fresh ciphertext");
        assert!(!conflicts(&base, &ours, &theirs, &c));
        let mut other_text = base.clone();
        set_name("Other".to_string())(&mut other_text, &c).unwrap();
        assert!(conflicts(&base, &ours, &other_text, &c));
    }

    fn private_room() -> (crate::room_data::Rooms, VerifyingKey, SigningKey) {
        let sk = SigningKey::from_bytes(&[9u8; 32]);
        let mut rooms = crate::room_data::Rooms {
            map: std::collections::HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: std::collections::HashMap::new(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        let vk = rooms.create_new_room_with_name(sk.clone(), "Room".into(), "Nick".into(), true);
        (rooms, vk, sk)
    }

    /// An edit sealed under one secret is not applied after the room's secret
    /// rotated: it is made again and sealed with the new one. This goes through
    /// the same prepare and apply the dialog uses (signing is the local key here
    /// where the dialog asks the delegate).
    #[test]
    fn a_secret_rotation_while_signing_makes_the_edit_again_under_the_new_secret() {
        let (mut rooms, vk, sk) = private_room();
        let room = rooms.map.get_mut(&vk).unwrap();
        let mutate: Mutation = std::rc::Rc::new(set_name("Renamed".to_string()));

        let job = prepare_for(Some(&*room), vk, "Room name", mutate, 2)
            .unwrap()
            .unwrap();
        assert_eq!(sealed_version(&job.new_config), Some(0));

        // The room's secret rotates while the edit waits to be signed.
        room.secrets.insert(1, [7u8; 32]);
        room.current_secret_version = Some(1);

        let signed = AuthorizedConfigurationV1::new(job.new_config.clone(), &sk);
        let outcome = apply_to_room(Some(&mut *room), &job, signed);
        assert!(
            matches!(
                outcome,
                ApplyOutcome::Stale {
                    conflict: false,
                    secret_only: true
                }
            ),
            "an edit sealed under the old secret must not be applied"
        );
        assert_eq!(
            room.room_state.configuration.configuration, job.room_state.configuration.configuration,
            "nothing was applied"
        );

        let job = prepare_for(Some(&*room), vk, "Room name", job.mutate.clone(), 1)
            .unwrap()
            .unwrap();
        assert_eq!(sealed_version(&job.new_config), Some(1));
        let signed = AuthorizedConfigurationV1::new(job.new_config.clone(), &sk);
        assert!(matches!(
            apply_to_room(Some(&mut *room), &job, signed),
            ApplyOutcome::Applied
        ));
        assert_eq!(
            sealed_version(&room.room_state.configuration.configuration),
            Some(1),
            "the published name is sealed with the secret current when it was applied"
        );
    }

    /// With the new secret not held, the re-made edit is refused, not sealed
    /// under the old one.
    #[test]
    fn a_rotation_to_a_secret_not_held_refuses_the_edit() {
        let (mut rooms, vk, _) = private_room();
        let room = rooms.map.get_mut(&vk).unwrap();
        room.current_secret_version = Some(5); // announced, but not held here
        let mutate: Mutation = std::rc::Rc::new(set_name("Renamed".to_string()));
        assert_eq!(
            prepare_for(Some(&*room), vk, "Room name", mutate, 2).err(),
            Some(SECRET_UNAVAILABLE.to_string())
        );
    }

    /// A room that is gone (left, or removed by a merge) is edited silently, not
    /// with an error toast.
    #[test]
    fn an_edit_for_a_room_that_is_gone_is_dropped_quietly() {
        let (_, vk, _) = private_room();
        let mutate: Mutation = std::rc::Rc::new(set_name("x".to_string()));
        assert!(matches!(
            prepare_for(None, vk, "Room name", mutate, 2),
            Ok(None)
        ));
    }

    /// Every write from the room-details dialog goes to the room it shows.
    /// `CURRENT_ROOM` can move while it is open, and must not decide.
    #[test]
    fn the_dialog_writes_to_its_own_room_not_the_current_one() {
        for (name, src) in [
            ("edit_room_modal.rs", include_str!("edit_room_modal.rs")),
            ("room_name_field.rs", include_str!("room_name_field.rs")),
        ] {
            let prod = src.split("#[cfg(test)]").next().unwrap();
            assert!(
                prod.contains("submit_config_edit("),
                "{name}: positive control"
            );
            for (n, line) in prod.lines().enumerate() {
                let code = line.split("//").next().unwrap();
                // The one legitimate read: clearing CURRENT_ROOM when the owner leaves.
                if code.contains("CURRENT_ROOM")
                    && !code.contains("owner_key == Some(room_vk)")
                    && !code.contains("CURRENT_ROOM.write().owner_key = None")
                    && !code.starts_with("use ")
                {
                    panic!("{name}:{}: `{}` reads CURRENT_ROOM", n + 1, line.trim());
                }
            }
        }
    }

    /// Leaving a room drops its queued edits before the room is removed.
    #[test]
    fn leaving_a_room_drops_its_queued_edits_first() {
        // Comments stripped, so commented-out code cannot satisfy the pin.
        let code = crate::util::strip_comments(include_str!("edit_room_modal.rs"));
        let prod = code.split("#[cfg(test)]").next().unwrap();
        let squashed: String = prod.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            squashed.contains("drop_queued_edits(&room_vk);ROOMS.write().leave_room(room_vk);"),
            "the leave handler must drop the room's queued edits before leave_room"
        );
    }

    /// Late results must not write a dead field's signal: every callback goes
    /// through `report_edit_result` or `try_set`.
    #[test]
    fn edit_results_are_written_fallibly() {
        for (name, src) in [
            ("edit_room_modal.rs", include_str!("edit_room_modal.rs")),
            ("room_name_field.rs", include_str!("room_name_field.rs")),
        ] {
            let prod = src.split("#[cfg(test)]").next().unwrap();
            // Clearing the error from a live handler is fine; a result that arrives
            // after the dialog may have closed is not.
            assert!(
                !prod.contains("config_error.set(refusal"),
                "{name}: a result written with a panicking set"
            );
            assert!(
                prod.contains("report_edit_result"),
                "{name}: positive control"
            );
        }
    }

    fn noop_edit(owner_key: VerifyingKey) -> PendingEdit {
        PendingEdit {
            owner_key,
            what: "test",
            mutate: std::rc::Rc::new(|_, _| Ok(())),
            done: Box::new(|_| {}),
        }
    }

    /// Edits waiting for a room the owner leaves are dropped from the queue; the
    /// other rooms' edits stay.
    #[test]
    fn leaving_a_room_drops_exactly_its_queued_edits() {
        let a = SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        let b = SigningKey::from_bytes(&[2u8; 32]).verifying_key();
        EDIT_QUEUE.with(|q| {
            let mut q = q.borrow_mut();
            q.clear();
            q.push_back(noop_edit(a));
            q.push_back(noop_edit(b));
            q.push_back(noop_edit(a));
        });
        drop_queued_edits(&a);
        EDIT_QUEUE.with(|q| {
            let owners: Vec<_> = q.borrow().iter().map(|e| e.owner_key).collect();
            assert_eq!(owners, vec![b]);
            q.borrow_mut().clear();
        });
    }

    /// An edit is made again on a configuration that moved; here the new
    /// preparation is refused (no signing key). The refusal is reported and the
    /// next queued edit still runs: the queue does not stall.
    #[test]
    fn a_refused_remake_reports_and_the_next_edit_still_runs() {
        use std::cell::Cell;
        use std::rc::Rc;
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            let (mut rooms, vk, _) = private_room();
            let mutate: Mutation = Rc::new(|c, _| {
                c.max_recent_messages = 150;
                Ok(())
            });
            let job = prepare_for(rooms.map.get(&vk), vk, "Test", mutate, 2)
                .unwrap()
                .unwrap();
            // The key is gone by the time the edit is made again.
            rooms.map.get_mut(&vk).unwrap().self_sk = None;
            *crate::components::app::ROOMS.write() = rooms;

            let other = SigningKey::from_bytes(&[2u8; 32]).verifying_key(); // no such room
            let next_ran = Rc::new(Cell::new(false));
            let flag = next_ran.clone();
            EDIT_QUEUE.with(|q| {
                let mut q = q.borrow_mut();
                q.clear();
                q.push_back(PendingEdit {
                    owner_key: other,
                    what: "Next",
                    mutate: Rc::new(|_, _| Ok(())),
                    done: Box::new(move |_| flag.set(true)),
                });
            });
            EDIT_IN_FLIGHT.with(|f| f.set(true));

            let reported = Rc::new(std::cell::RefCell::new(None));
            let sink = reported.clone();
            conclude(
                job,
                ApplyOutcome::Stale {
                    conflict: false,
                    secret_only: false,
                },
                Box::new(move |r| *sink.borrow_mut() = Some(r)),
            );
            assert!(
                matches!(&*reported.borrow(), Some(Some(_))),
                "refusal reported"
            );
            assert!(next_ran.get(), "the next queued edit must still run");
            assert!(!EDIT_IN_FLIGHT.with(|f| f.get()), "the queue is idle again");
        });
    }

    /// A room that is gone when the result arrives: nothing is applied, nothing
    /// is said, and the next edit runs.
    #[test]
    fn a_result_for_a_room_that_is_gone_is_dropped_and_the_next_edit_runs() {
        use std::cell::Cell;
        use std::rc::Rc;
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            let (rooms, vk, sk) = private_room();
            let mutate: Mutation = Rc::new(|c, _| {
                c.max_recent_messages = 150;
                Ok(())
            });
            let job = prepare_for(rooms.map.get(&vk), vk, "Test", mutate, 2)
                .unwrap()
                .unwrap();
            let signed = AuthorizedConfigurationV1::new(job.new_config.clone(), &sk);
            assert!(matches!(
                apply_to_room(None, &job, signed),
                ApplyOutcome::Gone
            ));

            let next_ran = Rc::new(Cell::new(false));
            let flag = next_ran.clone();
            let other = SigningKey::from_bytes(&[2u8; 32]).verifying_key();
            EDIT_QUEUE.with(|q| {
                let mut q = q.borrow_mut();
                q.clear();
                q.push_back(PendingEdit {
                    owner_key: other,
                    what: "Next",
                    mutate: Rc::new(|_, _| Ok(())),
                    done: Box::new(move |_| flag.set(true)),
                });
            });
            EDIT_IN_FLIGHT.with(|f| f.set(true));
            let said = Rc::new(std::cell::RefCell::new(None));
            let sink = said.clone();
            conclude(
                job,
                ApplyOutcome::Gone,
                Box::new(move |r| *sink.borrow_mut() = Some(r)),
            );
            assert_eq!(*said.borrow(), Some(None), "no message");
            assert!(next_ran.get());
        });
    }

    /// When only the secret kept rotating, the owner is told that, not that the
    /// settings were changed elsewhere; and an edit that seals nothing does not
    /// care about a rotation at all.
    #[test]
    fn rotations_get_their_own_message_and_only_matter_to_sealing_edits() {
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            let (mut rooms, vk, sk) = private_room();
            let room = rooms.map.get_mut(&vk).unwrap();
            let rename: Mutation = std::rc::Rc::new(set_name("Renamed".to_string()));
            let mut job = prepare_for(Some(&*room), vk, "Room name", rename, 0)
                .unwrap()
                .unwrap();
            assert!(job.seals);
            let said = std::rc::Rc::new(std::cell::RefCell::new(None));
            let sink = said.clone();
            conclude(
                job,
                ApplyOutcome::Stale {
                    conflict: false,
                    secret_only: true,
                },
                Box::new(move |r| *sink.borrow_mut() = Some(r)),
            );
            assert_eq!(*said.borrow(), Some(Some(SECRET_CHANGED.to_string())));

            // A numeric edit seals nothing: a rotation does not make it stale.
            let numeric: Mutation = std::rc::Rc::new(|c, _| {
                c.max_recent_messages = 150;
                Ok(())
            });
            job = prepare_for(Some(&*room), vk, "Max", numeric, 2)
                .unwrap()
                .unwrap();
            assert!(!job.seals);
            room.secrets.insert(1, [7u8; 32]);
            room.current_secret_version = Some(1);
            let signed = AuthorizedConfigurationV1::new(job.new_config.clone(), &sk);
            assert!(matches!(
                apply_to_room(Some(&mut *room), &job, signed),
                ApplyOutcome::Applied
            ));
        });
    }

    /// Two different values this device cannot read look the same as text (the
    /// placeholder has only the length and version), so they are compared as
    /// sealed bytes.
    #[test]
    fn unreadable_values_are_compared_as_sealed_bytes() {
        let (base, _) = owned();
        let c = ctx(false, 0); // holds no secrets
        let secret = [1u8; 32];
        let mut x = base.clone();
        x.display.name = river_core::ecies::seal_bytes(b"aaaa", &secret, 0);
        let mut y = base.clone();
        y.display.name = river_core::ecies::seal_bytes(b"bbbb", &secret, 0);
        assert_eq!(c.shown(&x.display.name), c.shown(&y.display.name));
        assert_eq!(changed_fields(&x, &y, &c), vec!["display.name"]);
        assert!(changed_fields(&x, &x, &c).is_empty());
    }

    /// The text a field shows for a value this device cannot decrypt is never
    /// saved as the name or description, and the owner is told. The placeholder
    /// here is made from a real unreadable value, not typed by hand.
    #[test]
    fn a_placeholder_is_never_set_as_the_name_or_description() {
        let (mut held, _) = owned();
        let c = ctx(false, 0);
        let before = held.clone();
        let unreadable = river_core::ecies::seal_bytes(b"Hello world", &[3u8; 32], 0);
        let placeholder = c.shown(&unreadable);
        assert!(looks_like_undecryptable_placeholder(&placeholder));
        assert_eq!(
            set_name(placeholder.clone())(&mut held, &c),
            Err(PLACEHOLDER_NOT_SAVED.to_string())
        );
        assert_eq!(
            set_description(placeholder)(&mut held, &c),
            Err(PLACEHOLDER_NOT_SAVED.to_string())
        );
        assert_eq!(held, before);
    }

    /// Only the exact placeholder format is refused: a name that merely looks
    /// similar is a name.
    #[test]
    fn look_alike_names_are_saved() {
        for name in [
            "[Encrypted: the album]",
            "[Encrypted: 5 bytes]",
            "[Encrypted: 5 bytes, vx]",
            "[Encrypted: 5 bytes, v1] and more",
            "Encrypted: 5 bytes, v1",
        ] {
            assert!(!looks_like_undecryptable_placeholder(name), "{name}");
        }
        let (mut held, _) = owned();
        set_name("[Encrypted: the album]".to_string())(&mut held, &ctx(false, 0)).unwrap();
        assert_eq!(
            held.display.name.to_string_lossy(),
            "[Encrypted: the album]"
        );
    }

    #[test]
    fn a_question_the_room_already_answered_is_withdrawn() {
        assert!(confirm_withdrawn(Some(true), true)); // asked to open, now open
        assert!(confirm_withdrawn(Some(false), false)); // asked to close, now closed
        assert!(!confirm_withdrawn(Some(true), false)); // still to be answered
        assert!(!confirm_withdrawn(Some(false), true));
        assert!(!confirm_withdrawn(None, true));
        assert!(!confirm_withdrawn(None, false));
    }

    #[test]
    fn a_refused_open_that_found_the_room_open_is_a_success() {
        let elsewhere = Some(CHANGED_ELSEWHERE.to_string());
        let rotated = Some(SECRET_CHANGED.to_string());
        assert_eq!(
            settle_admission_refusal(elsewhere.clone(), true, Some(true)),
            None
        );
        assert_eq!(
            settle_admission_refusal(elsewhere.clone(), false, Some(false)),
            None
        );
        assert_eq!(settle_admission_refusal(rotated, true, Some(true)), None);
        // Not what was asked: still reported (a close that left the room open).
        assert_eq!(
            settle_admission_refusal(elsewhere.clone(), true, Some(false)),
            elsewhere
        );
        assert_eq!(
            settle_admission_refusal(elsewhere.clone(), false, Some(true)),
            elsewhere
        );
        // The room cannot be read (gone, or the read failed): the refusal stands.
        assert_eq!(
            settle_admission_refusal(elsewhere.clone(), false, None),
            elsewhere
        );
        assert_eq!(
            settle_admission_refusal(elsewhere.clone(), true, None),
            elsewhere
        );
        // Another refusal, or none.
        let other = Some("nope".to_string());
        assert_eq!(
            settle_admission_refusal(other.clone(), true, Some(true)),
            other
        );
        assert_eq!(settle_admission_refusal(None, true, Some(true)), None);
    }

    /// A build that cannot open rooms refuses to open a closed one, whatever
    /// asked and however late; it still closes, and keeps an open room open.
    #[test]
    fn a_build_without_the_open_actions_never_opens_a_closed_room() {
        let (closed, _) = owned();
        let c = ctx(false, 0);
        let mut c1 = closed.clone();
        assert_eq!(
            admission_edit(true, false)(&mut c1, &c),
            Err(crate::util::open_admission::OPEN_NOT_AVAILABLE.to_string())
        );
        assert!(c1.public_admission.is_none());
        let mut c2 = closed.clone();
        admission_edit(true, true)(&mut c2, &c).unwrap();
        assert!(c2.public_admission.is_some());
        // Open already: staying open and closing both go through without the switch.
        let mut c3 = c2.clone();
        admission_edit(true, false)(&mut c3, &c).unwrap();
        assert_eq!(c3, c2);
        admission_edit(false, false)(&mut c3, &c).unwrap();
        assert!(c3.public_admission.is_none());
    }

    #[test]
    fn listed_edit_and_refusal_settling() {
        let (closed, _) = owned();
        let c = ctx(false, 0);
        let mut c1 = closed.clone();
        assert_eq!(
            listed_edit(true)(&mut c1, &c),
            Err(crate::util::open_admission::LISTED_REQUIRES_OPEN.to_string())
        );

        let mut open = crate::util::open_admission::with_admission(closed, true);
        listed_edit(true)(&mut open, &c).unwrap();
        assert!(open.public_admission.as_ref().unwrap().listed);
        listed_edit(false)(&mut open, &c).unwrap();
        assert!(!open.public_admission.as_ref().unwrap().listed);

        assert_eq!(
            settle_listed_refusal(Some(CHANGED_ELSEWHERE.to_string()), true, Some(true)),
            None
        );
        assert_eq!(
            settle_listed_refusal(Some(CHANGED_ELSEWHERE.to_string()), true, Some(false)),
            Some(CHANGED_ELSEWHERE.to_string())
        );
        assert_eq!(
            settle_listed_refusal(Some(CHANGED_ELSEWHERE.to_string()), false, None),
            Some(CHANGED_ELSEWHERE.to_string())
        );
    }
}
