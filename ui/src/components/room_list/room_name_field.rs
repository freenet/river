use super::edit_room_modal::{
    modal_room, report_edit_result, set_name, submit_config_edit, ConfigError,
};
use crate::components::app::{EDIT_ROOM_MODAL, ROOMS};
use crate::util::ecies::unseal_text_or_placeholder;
use dioxus::logger::tracing::*;
use dioxus::prelude::*;
use river_core::room_state::configuration::Configuration;

/// Whether a keydown in the room-name input should commit the value and close
/// the edit-room dialog (freenet/river#21).
///
/// Only the plain `Enter` key triggers it. In particular this returns `false`
/// for `Key::Process`, which is what browsers report for the `Enter` keystroke
/// that *confirms an IME composition* (e.g. selecting a CJK candidate) — we must
/// not close the dialog on that keystroke. Extracted as a pure function so the
/// IME-vs-submit decision is unit-testable without a Dioxus runtime.
fn enter_commits_and_closes(key: &Key) -> bool {
    key == &Key::Enter
}

/// The room's stored name, decrypted with whatever room secrets are available
/// locally.
///
/// Kept out of the render body deliberately, for the same reason as
/// `edit_room_modal::stored_description`: it clones the room's whole secret set
/// and runs an ECIES unseal, and `oninput` re-renders this field on every
/// keystroke, so in the render body that is per-character work on the typing
/// path. It is needed only to seed the editing signal at mount.
///
/// Must not call any hook: it runs inside `use_signal`'s initializer, which
/// evaluates while the scope's hook list is mutably borrowed.
fn stored_room_name(config: &Configuration) -> String {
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
    unseal_text_or_placeholder(&config.display.name, &secrets)
}

/// `is_owner` means "may edit this room's name", which the caller
/// (`EditRoomModal::user_can_edit`) computes as ownership AND holding the local
/// signing key — the rename is signed, so the public half alone is not enough.
#[component]
pub fn RoomNameField(config: Configuration, is_owner: bool) -> Element {
    let seed_config = config.clone();
    let mut room_name = use_signal(move || stored_room_name(&seed_config));
    // Whether the owner has typed in this field. The field shows the name the
    // room had when the dialog opened, which may be out of date by now (renamed
    // on another device) or a placeholder for a name this device cannot read;
    // saving it untouched, as Enter does, would put that text over the room's
    // real name. An untouched field is no edit.
    let mut touched = use_signal(|| false);
    // What the field showed when it opened. A `change` event carrying anything
    // else is the owner's edit (a native `change` only fires after the value
    // changed), so it counts as typing even where no `input` event came first.
    let initial = use_hook(|| room_name.peek().clone());
    let config_error = use_signal(|| None::<String>);

    // Save the room name. Takes the value as a `String` (rather than a raw
    // form event) so the same logic can be driven from both `onchange` (commit
    // on blur / native Enter) and the explicit `onkeydown` Enter handler below,
    // which needs to commit the current value *before* closing the modal —
    // closing unmounts the input, so a deferred `onchange` would never fire and
    // the edit would be lost.
    //
    // Returns whether the edit was refused before signing (the reason is then
    // shown under the field), so the Enter handler keeps the dialog open. An
    // edit that waits behind others is refused, if at all, after the dialog
    // may have closed: `report_edit_result` then shows the reason in a toast.
    let mut save_room_name = move |new_name: String| -> bool {
        if !is_owner || !*touched.peek() {
            return false;
        }

        info!("Updating room name");
        if !new_name.is_empty() {
            room_name.set(new_name.clone());

            // The room the dialog shows, not the current room (which can move
            // while the dialog is open).
            let Some(owner_key) = modal_room() else {
                return false;
            };

            // Sealed when signed, with the room's secret as it is then (privacy
            // guard for freenet/river#299). A refusal for a missing secret keeps
            // what was typed and, when it is known at once, keeps the dialog
            // open on Enter.
            submit_config_edit(owner_key, "Room name", set_name(new_name), move |refusal| {
                report_edit_result(config_error, refusal)
            })
            .is_some()
        } else {
            error!("Room name is empty");
            false
        }
    };

    rsx! {
        div { class: "mb-4",
            label {
                r#for: "room-name-input",
                class: "block text-sm font-medium text-text-muted mb-2",
                "Room Name"
            }
            input {
                id: "room-name-input",
                "data-testid": "room-name-input",
                class: "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text placeholder-text-muted focus:outline-none focus:border-text-muted disabled:opacity-50 disabled:cursor-not-allowed",
                value: "{room_name}",
                readonly: !is_owner,
                disabled: !is_owner,
                // Track the live value so the Enter handler can commit it
                // before the modal (and this input) unmount.
                oninput: move |evt: dioxus_core::Event<FormData>| {
                    room_name.set(evt.value().to_string());
                    touched.set(true);
                },
                onchange: {
                    let mut save_room_name = save_room_name.clone();
                    let initial = initial.clone();
                    move |evt: dioxus_core::Event<FormData>| {
                        let value = evt.value().to_string();
                        if value != initial {
                            touched.set(true);
                        }
                        save_room_name(value);
                    }
                },
                onkeydown: move |evt: dioxus_core::Event<KeyboardData>| {
                    // Commit + close the dialog on Enter (freenet/river#21).
                    // The dialog auto-saves on change, so this just makes Enter
                    // a one-keystroke "done" for a rename. IME composition
                    // reports `Key::Process` (not `Key::Enter`) for the confirm
                    // keystroke, so this does not fire mid-composition.
                    // Non-owners can't edit, so closing on Enter for them is
                    // just a quick dismiss. A refused edit keeps the dialog
                    // open, so the owner sees why under the field.
                    if enter_commits_and_closes(&evt.key()) {
                        evt.prevent_default();
                        let value = room_name.read().clone();
                        if !save_room_name(value) {
                            crate::util::defer(move || {
                                EDIT_ROOM_MODAL.write().room = None;
                            });
                        }
                    }
                },
            }
            ConfigError { error: config_error() }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Pin the Enter-commits-and-closes semantics for the edit-room dialog
    //! (freenet/river#21), including the IME-composition carve-out: the
    //! `Enter` keystroke that confirms an IME candidate is reported by the
    //! browser as `Key::Process`, and must NOT close the dialog.
    use super::*;

    #[test]
    fn enter_commits_and_closes_the_dialog() {
        assert!(enter_commits_and_closes(&Key::Enter));
    }

    #[test]
    fn ime_composition_confirm_does_not_close() {
        // Browsers report `Process` (DOM `keyCode` 229) for the Enter that
        // confirms an IME composition. Closing on it would discard a
        // half-composed name, so it must be a no-op here.
        assert!(!enter_commits_and_closes(&Key::Process));
    }

    #[test]
    fn other_keys_do_not_close() {
        for key in [
            Key::Escape,
            Key::Tab,
            Key::Backspace,
            Key::Character("a".to_string()),
            Key::ArrowDown,
        ] {
            assert!(
                !enter_commits_and_closes(&key),
                "{key:?} should not commit-and-close"
            );
        }
    }
}
