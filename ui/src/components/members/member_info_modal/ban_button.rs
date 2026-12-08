use crate::components::app::{CURRENT_ROOM, MEMBER_INFO_MODAL, ROOMS};
use crate::room_data::RoomData;
use crate::util::get_current_system_time;
use dioxus::logger::tracing::{error, info, warn};
use dioxus::prelude::*;
use freenet_scaffold::ComposableState;
use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
use river_core::room_state::member::MemberId;
use river_core::room_state::privacy::PrivacyMode;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1Delta};

#[component]
pub fn BanButton(member_to_ban: MemberId, can_ban: bool, nickname: String) -> Element {
    // Memos
    let current_room_data_signal: Memo<Option<RoomData>> = use_memo(move || {
        // freenet/river#555: anchor before the fallible ROOMS read below.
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

    let mut show_confirmation = use_signal(|| false);

    let execute_ban = move |_| {
        if let (Some(current_room), Some(room_data)) = (
            CURRENT_ROOM.read().owner_key,
            current_room_data_signal.read().as_ref(),
        ) {
            let room_key = room_data.room_key();
            // Banning signs a `UserBan`, so it needs the private half. A room
            // whose blob carries no local signing key simply cannot ban;
            // refuse the action rather than panicking.
            let Some(self_sk) = room_data.signing_key().cloned() else {
                warn!("Cannot ban: no local signing key for this room");
                return;
            };
            let room_state_clone = room_data.room_state.clone();
            let banned_by = MemberId::from(&self_sk.verifying_key());

            // THE ACTION BOUNDARY for "nobody may ban themselves out of the
            // room" (freenet/river#478, direct AND transitive).
            //
            // `ban_gate` refuses it and the modal renders an explanation in
            // place of this button, but both of those are render-time: this
            // function trusts a `member_to_ban` PROP and re-checks nothing, so
            // any future call site that passes `can_ban: true` would execute
            // the ban. Such a ban is contract-VALID and cascades to the
            // banner's whole invite subtree, so the capability has to be
            // unreachable rather than merely un-rendered.
            //
            // Same predicate as the render gate — deliberately not a
            // re-derivation, so the two cannot drift.
            if let Some(reason) = crate::components::members::self_removing_ban_reason(
                &room_data.room_state.members,
                banned_by,
                member_to_ban,
            ) {
                warn!("Refusing a ban that would remove you from the room (freenet/river#478): {reason}");
                return;
            }

            let ban = UserBan {
                owner_member_id: MemberId::from(&current_room),
                banned_at: get_current_system_time().into(),
                banned_user: member_to_ban,
            };

            // Whether the room is private — drives the synchronous
            // post-ban secret rotation below. We capture this before
            // the spawn_local because the room_state read happened above.
            let is_private = room_data
                .room_state
                .configuration
                .configuration
                .privacy_mode
                == PrivacyMode::Private;

            // Close modal immediately for better UX
            crate::util::defer(move || {
                MEMBER_INFO_MODAL.with_mut(|modal| {
                    modal.member = None;
                });
            });

            crate::util::safe_spawn_local(async move {
                // Serialize ban to CBOR for signing
                let mut ban_bytes = Vec::new();
                if let Err(e) = ciborium::ser::into_writer(&ban, &mut ban_bytes) {
                    error!("Failed to serialize ban for signing: {:?}", e);
                    return;
                }

                // Sign using delegate with fallback to local signing
                let signature =
                    crate::signing::sign_ban_with_fallback(room_key, ban_bytes, &self_sk).await;

                let authorized_ban = AuthorizedUserBan::with_signature(ban, banned_by, signature);

                let delta = ChatRoomStateV1Delta {
                    bans: Some(vec![authorized_ban]),
                    ..Default::default()
                };

                // Defer ROOMS mutation to a clean execution context to
                // prevent RefCell re-entrant borrow panics.
                crate::util::defer(move || {
                    ROOMS.with_mut(|rooms| {
                        if let Some(room_data_mut) = rooms.map.get_mut(&current_room) {
                            if let Err(e) = room_data_mut.room_state.apply_delta(
                                &room_state_clone,
                                &ChatRoomParametersV1 {
                                    owner: current_room,
                                },
                                &Some(delta),
                            ) {
                                error!("Failed to apply ban delta: {:?}", e);
                            } else {
                                info!(
                                    "Successfully applied ban delta for member {:?}",
                                    member_to_ban
                                );

                                // Synchronous UI-side secret rotation
                                // (#228 PR 2 v2). Restored from the
                                // original PR which had removed it on the
                                // assumption the delegate would handle
                                // every case — but the delegate runs
                                // asynchronously via ContractNotification
                                // round-trip, which leaks the owner's
                                // next message to the just-banned member
                                // before rotation lands. Rotating here
                                // closes that window. The delegate path
                                // still runs in parallel; both derive the
                                // same secret (`derive_room_secret`) and
                                // seal byte-identical wraps and blobs
                                // (`pq_secrets::owner_distribution`), and
                                // the contract keeps one version record by
                                // its tie-break (private-rooms.md).
                                if is_private {
                                    // Rotating may first publish the
                                    // owner's post-quantum key, so the
                                    // parent state is taken after it.
                                    let rotation = room_data_mut.rotate_secret();
                                    let captured_state =
                                        room_data_mut.room_state.clone();
                                    match rotation {
                                        Ok(secrets_delta) => {
                                            let rotation_delta = ChatRoomStateV1Delta {
                                                secrets: Some(secrets_delta),
                                                ..Default::default()
                                            };
                                            if let Err(e) =
                                                room_data_mut.room_state.apply_delta(
                                                    &captured_state,
                                                    &ChatRoomParametersV1 {
                                                        owner: current_room,
                                                    },
                                                    &Some(rotation_delta),
                                                )
                                            {
                                                error!(
                                                    "Failed to apply rotation delta after ban: {:?}",
                                                    e
                                                );
                                            } else {
                                                info!(
                                                    "Synchronous secret rotation after ban succeeded"
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            warn!(
                                                "Could not rotate secret after ban: {} \
                                                 — delegate will rotate asynchronously",
                                                e
                                            );
                                        }
                                    }
                                }

                                // #310: both apply_delta calls above (ban, and
                                // the post-ban rotation) re-run the public-only
                                // rebuild_actions_state, wiping private edits/
                                // reactions. Re-derive them with decryption once
                                // here, after the (possibly rotated) secret is in
                                // place. No-op on public rooms.
                                room_data_mut.rebuild_private_actions_state();
                            }
                        }
                    });

                    // Mark room as needing sync to propagate ban and rotation
                    crate::components::app::mark_needs_sync(current_room);
                    info!("Marked room for synchronization after ban");
                });
            });
        }
    };

    let on_close_ban = use_callback(move |_| show_confirmation.set(false));

    if can_ban {
        rsx! {
            div {
                button {
                    class: "px-4 py-2 bg-danger hover:bg-danger-hover text-white font-medium rounded-lg transition-colors whitespace-nowrap",
                    onclick: move |_| show_confirmation.set(true),
                    "Ban User"
                }

                if *show_confirmation.read() {
                    // Confirmation modal
                    div {
                        class: "fixed inset-0 z-50 flex items-center justify-center",
                        crate::modal_a11y::DialogA11yGuard {
                            dialog_id: "confirm-ban-modal".to_string(),
                            on_close: Some(on_close_ban),
                        }
                        // Overlay
                        div {
                            class: "absolute inset-0 bg-black/50",
                            onclick: move |_| show_confirmation.set(false)
                        }
                        // Modal content
                        div {
                            id: "confirm-ban-modal",
                            role: "dialog",
                            "aria-modal": "true",
                            "aria-labelledby": "confirm-ban-modal-title",
                            tabindex: "-1",
                            class: "relative z-10 w-full max-w-md mx-4 bg-panel rounded-xl shadow-xl border border-border",
                            // Header
                            div {
                                class: "px-6 py-4 border-b border-border flex items-center justify-between",
                                h2 {
                                    id: "confirm-ban-modal-title",
                                    class: "text-[16px] font-semibold text-text",
                                    "Confirm Ban"
                                }
                                button {
                                    r#type: "button",
                                    class: "p-1 text-text-muted hover:text-text transition-colors",
                                    title: "Close dialog",
                                    "aria-label": "Close dialog",
                                    onclick: move |_| show_confirmation.set(false),
                                    span { "aria-hidden": "true", "✕" }
                                }
                            }

                            // Body
                            div {
                                class: "px-6 py-4",
                                p { class: "text-[15px] text-text",
                                    "Are you sure you want to ban "
                                    span { class: "font-semibold", "{nickname}" }
                                    " (ID: "
                                    code { class: "text-sm bg-surface px-1 rounded", "{member_to_ban}" }
                                    ")? This action cannot be undone."
                                }
                            }

                            // Footer
                            div {
                                class: "px-6 py-4 border-t border-border flex justify-end gap-3",
                                button {
                                    class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                                    onclick: move |_| show_confirmation.set(false),
                                    "Cancel"
                                }
                                button {
                                    class: "px-4 py-2 bg-danger hover:bg-danger-hover text-white font-medium rounded-lg transition-colors",
                                    onclick: execute_ban,
                                    "Yes, Ban User"
                                }
                            }
                        }
                    }
                }
            }
        }
    } else {
        rsx! { "" }
    }
}
