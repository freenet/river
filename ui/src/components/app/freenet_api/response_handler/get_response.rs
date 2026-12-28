use crate::components::app::freenet_api::backward_probe::{
    deliver_probe_absent, deliver_probe_response, start_backward_probe, start_rekey_merge,
    RekeyStart,
};
use crate::components::app::freenet_api::error::SynchronizerError;
use crate::components::app::freenet_api::error_report::{
    ErrorReport, LABEL_DISCONNECTED, LABEL_INVALID_OPERATION, LABEL_ROOM_FULL,
};
use crate::components::app::freenet_api::response_handler::update_notification::{
    clear_upgrade_target, follow_upgrade_pointer_if_needed, upgrade_target_owner,
};
use crate::components::app::freenet_api::room_synchronizer::{
    compute_update_data, RoomSynchronizer,
};
use crate::components::app::notifications::mark_initial_sync_complete;
use crate::components::app::sync_info::{RoomSyncStatus, SYNC_INFO};
use crate::components::app::{
    MobileView, CURRENT_ROOM, MOBILE_VIEW, PENDING_INVITES, ROOMS, WEB_API,
};
use crate::constants::ROOM_CONTRACT_WASM;
use crate::invites::{InviteNotFoundStep, PendingRoomStatus};
use crate::room_data::RoomData;
use crate::util::{
    from_cbor_slice, get_current_system_time, owner_vk_to_contract_key, to_cbor_vec,
    try_from_cbor_slice,
};
use dioxus::logger::tracing::{error, info, warn};
use dioxus::prelude::ReadableExt;
use freenet_stdlib::client_api::{ClientRequest, ContractRequest};
use freenet_stdlib::prelude::{
    ContractCode, ContractContainer, ContractInstanceId, ContractKey, ContractWasmAPIVersion,
    Parameters, UpdateData, WrappedContract, WrappedState,
};
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::sync::Arc;

pub async fn handle_get_response(
    _room_synchronizer: &mut RoomSynchronizer,
    key: ContractKey,
    _contract: Vec<u8>,
    state: Vec<u8>,
) -> Result<(), SynchronizerError> {
    info!("Received get response for key {key}");

    // River's own pointer records (freenet/river#580): not a room.
    if crate::components::app::freenet_api::generation_watch::deliver_state(key.id(), &state) {
        return Ok(());
    }

    // A short room link's resolver entry (freenet/river#973), or the share
    // dialog's check that one exists: not a room.
    if crate::short_resolve::deliver_state(key.id(), &state) {
        return Ok(());
    }

    // The room an open invitation dialog names (it only reads the answer),
    // and a public room opened by `?room=` link (freenet/river#513), viewed
    // read-only: neither is one of the user's rooms. Both are offered the
    // answer, because the viewer may be showing the very room the dialog is
    // about; stopping at the first claim would starve the other.
    let preview_took = crate::invite_preview::deliver_state(key.id(), &state);
    if crate::public_room::deliver_state(key.id(), &state) || preview_took {
        return Ok(());
    }

    // Atlas's room index or its pointer, read for Discover Rooms
    // (freenet/river#975): not a room.
    if crate::discover_index::deliver_state(key.id(), &state) {
        return Ok(());
    }

    // Backward-probe routing (freenet/river#292): a GET response whose
    // contract id matches an outstanding legacy-key probe is for a
    // *previous* room-contract generation. It cannot be resolved to an
    // owner via SYNC_INFO / ROOMS (both keyed by the CURRENT contract
    // id), so route it into the probe handler before any other lookup.
    // A late answer to a legacy-key GET the probe's watchdog had already
    // given up on is consumed here too, not mistaken for a room's.
    if deliver_probe_response(*key.id(), &state).await {
        return Ok(());
    }

    // First try to find the owner_vk from SYNC_INFO
    let owner_vk = SYNC_INFO.read().get_owner_vk_for_instance_id(key.id());

    // Upgrade-pointer-target fallback (freenet/river#292 multi-hop): a
    // GET response for a contract reached by following an upgrade
    // pointer is keyed by a NEWER contract id that isn't in SYNC_INFO or
    // ROOMS. Resolve it via the upgrade-target side-table.
    let owner_vk = owner_vk.or_else(|| upgrade_target_owner(key.id()));

    // If we couldn't find it in SYNC_INFO, try fallback mechanisms
    let owner_vk = if owner_vk.is_none() {
        // This is a fallback mechanism in case SYNC_INFO wasn't properly set up
        warn!(
            "Owner VK not found in SYNC_INFO for contract ID: {}, trying fallback",
            key.id()
        );

        // First try PENDING_INVITES
        let pending_invites = PENDING_INVITES.read();
        let mut found_owner_vk = None;

        for (owner_key, _) in pending_invites.map.iter() {
            let contract_key = owner_vk_to_contract_key(owner_key);
            if contract_key.id() == key.id() {
                info!(
                    "Found matching owner key in pending invites: {:?}",
                    MemberId::from(*owner_key)
                );
                found_owner_vk = Some(*owner_key);
                break;
            }
        }
        drop(pending_invites);

        // If not in pending invites, try ROOMS (for refresh after suspension)
        if found_owner_vk.is_none() {
            let rooms = ROOMS.read();
            for (owner_key, room_data) in rooms.map.iter() {
                if room_data.contract_key.id() == key.id() {
                    info!(
                        "Found matching owner key in existing rooms: {:?}",
                        MemberId::from(*owner_key)
                    );
                    found_owner_vk = Some(*owner_key);
                    break;
                }
            }
        }

        found_owner_vk
    } else {
        owner_vk
    };

    // Now check if this is for a pending invitation or an existing room needing refresh
    if let Some(owner_vk) = owner_vk {
        let is_pending_invite = PENDING_INVITES.read().map.contains_key(&owner_vk);
        let is_existing_room = ROOMS.read().map.contains_key(&owner_vk);

        // Multi-hop upgrade chain (freenet/river#292, Task 1): if the
        // contract whose state we just GET'd carries an `OptionalUpgradeV1`
        // pointer to a *newer* contract, follow it — and because the GET
        // response for that newer contract is itself routed back through
        // here, a pointer→pointer→pointer chain is walked to its end.
        // `follow_upgrade_pointer_if_needed` carries the cycle / hop-cap
        // guards. We pass `key.id()` as `delivered_from` so a pointer
        // that targets the contract that just delivered it is not
        // chased into an infinite loop.
        //
        // Decode defensively (`try_from_cbor_slice`): this state can come
        // from a cross-generation pointer target whose `ChatRoomStateV1`
        // layout the current type cannot decode — same hazard the backward
        // probe guards against. An undeserializable state simply means
        // "no upgrade pointer to follow", so the chain terminates here.
        if let Some(probed_state) = try_from_cbor_slice::<ChatRoomStateV1>(&state) {
            follow_upgrade_pointer_if_needed(&probed_state, &owner_vk, Some(*key.id()));
        }
        // This GET response consumed any outstanding upgrade-target
        // side-table entry for this contract id.
        clear_upgrade_target(key.id());

        if is_pending_invite {
            info!("This is a subscription for a pending invitation, adding state");
            let retrieved_state: ChatRoomStateV1 = from_cbor_slice::<ChatRoomStateV1>(&state);

            // Structural backstop for freenet/river#365 (this issue, #367):
            // short-circuit the full new-member accept when the user is
            // ALREADY a member of this room under the per-room identity they
            // already hold (`RoomData.self_sk`).
            //
            // Every invitation carries a freshly generated
            // `invitee_signing_key`, so accepting one always introduces a NEW
            // key/MemberId. If we reach here for a room the user is already in
            // — e.g. the accept-time guard in
            // `receive_invitation_modal::accept_invitation` fell through
            // because `ROOMS.try_read()` was momentarily unreadable, or some
            // future caller populated `PENDING_INVITES` for an existing room —
            // running the full accept would:
            //   * PUT a DUPLICATE member entry (`build_state_for_put`),
            //   * overwrite `self_sk` with the fresh key, ORPHANING the
            //     original membership (the original #365 mechanism), and
            //   * record the fresh key's `self_authorized_member` /
            //     `self_member_info` (`record_invite_credentials`).
            //
            // A partial backstop that guarded ONLY the `self_sk` overwrite was
            // rejected by external review on PR #366: it left `self_sk` and the
            // recorded self-credentials pointing at DIFFERENT keys — a split,
            // internally inconsistent local state. The correct fix is to
            // short-circuit the ENTIRE accept here, BEFORE `build_state_for_put`:
            // treat it as a no-op refresh (merge the retrieved state,
            // repopulate secrets, clear the pending invite) so nothing —
            // membership, credentials, or `self_sk` — is mutated toward the
            // fresh key.
            //
            // This is best-effort in the same sense as the accept-time guard:
            // it only fires when `ROOMS` is readable. If `ROOMS` is genuinely
            // unreadable we fall through to the normal accept (the prior
            // behavior for that rare case). A genuine rejoin after leaving is
            // unaffected — `leave_room` drops the room from `ROOMS`, so the
            // held `self_sk` is no longer a member and this guard does not fire.
            //
            // Membership is judged against the freshly-fetched CANONICAL
            // `retrieved_state`, not the local ROOMS snapshot. The local
            // snapshot only supplies WHICH key we hold (`self_sk`); whether
            // that key is currently a member is decided by the authoritative
            // network state. Judging it from the local snapshot alone would
            // wrongly suppress a legitimate rejoin when that snapshot is STALE:
            // if the user was pruned for inactivity or removed/banned remotely,
            // local ROOMS may still list their held key while the canonical
            // state no longer does. In that case the user genuinely needs to
            // publish the invitation's fresh key, so we must fall through to
            // the normal accept. (Codex review of this PR.)
            let held_self_vk = ROOMS.try_read().ok().and_then(|rooms| {
                rooms
                    .map
                    .get(&owner_vk)
                    .and_then(|rd| rd.self_verifying_key())
            });
            let already_member_under_held_key = held_self_vk.is_some_and(|self_vk| {
                held_key_is_member(&owner_vk, &retrieved_state.members.members, &self_vk)
            });
            if already_member_under_held_key {
                info!(
                    "GET response for pending invite to room {:?}: already a member under \
                     the held self_sk — refreshing instead of re-joining (freenet/river#367)",
                    MemberId::from(owner_vk)
                );

                // Refresh-only: merge the retrieved network state into the
                // existing RoomData and repopulate secrets, exactly as the
                // existing-room refresh path does. Do NOT touch `self_sk`,
                // membership, or self-credentials. Deferred (like every other
                // ROOMS mutation in this handler) to avoid a borrow conflict
                // with the synchronous signal reads above.
                crate::util::defer(move || {
                    let purges_healed = ROOMS.with_mut(|rooms| {
                        let Some(room_data) = rooms.map.get_mut(&owner_vk) else {
                            return false;
                        };
                        let params = ChatRoomParametersV1 { owner: owner_vk };
                        match crate::room_data::merge_converging(
                            &mut room_data.room_state,
                            &params,
                            &retrieved_state,
                        ) {
                            Ok(_) => {
                                room_data.capture_self_membership_data(&params);
                                let _ = room_data.repopulate_secrets_from_state();
                                // A DM purge this device signed that the
                                // network's winning envelope omits.
                                room_data.heal_own_purges()
                            }
                            Err(e) => {
                                error!(
                                    "Re-accept refresh: failed to merge state for room \
                                     {:?}: {}",
                                    MemberId::from(owner_vk),
                                    e
                                );
                                false
                            }
                        }
                    });
                    if purges_healed {
                        crate::components::app::mark_needs_sync(owner_vk);
                    }
                });

                // Move the room out of `Subscribing` in SYNC_INFO.
                // `process_rooms()` set `RoomSyncStatus::Subscribing` before
                // sending this pending-invite GET (with `subscribe: false`);
                // the refresh path neither PUTs nor subscribes, so without
                // intervention the room would sit in `Subscribing` until the
                // retry/timeout machinery fired.
                //
                // We reset to `Disconnected`, NOT `Subscribed`: this GET never
                // established a subscription, and the room may genuinely not be
                // subscribed yet (e.g. a stale pending invite surviving a
                // reload/reconnect, or an imported room). `Disconnected` is the
                // status `rooms_awaiting_subscription` keys on, so
                // `process_rooms`'s existing-room path will establish a real
                // subscription (a subscribe GET, or a seeding PUT if the
                // network lacks the room, freenet/river#757); either is
                // idempotent and self-healing if the room was in fact already
                // subscribed.
                // Marking `Subscribed` here would instead suppress that path
                // and could leave an unsubscribed room silently not receiving
                // updates. (Codex review of this PR.)
                crate::util::defer(move || {
                    SYNC_INFO.with_mut(|sync_info| {
                        sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Disconnected);
                    });
                });

                // Clear the now-moot pending invite. Close the modal, and open
                // the room if the user clicked Accept or has nothing else open,
                // matching a normal completed accept (freenet/river#557).
                crate::util::defer(move || finish_invite_join(owner_vk));

                return Ok(());
            }

            // Get the pending invite data once to avoid multiple reads
            let (self_sk, authorized_member, preferred_nickname, room_secrets) = {
                let pending_invites = PENDING_INVITES.read();
                let invite = &pending_invites.map[&owner_vk];
                (
                    invite.invitee_signing_key.clone(),
                    invite.authorized_member.clone(),
                    invite.preferred_nickname.clone(),
                    invite.room_secrets.clone(),
                )
            };

            // The room secrets the inviter embedded in the invitation
            // (private rooms only). These let the invitee read the room —
            // and seal their own nickname — immediately, before the owner
            // delegate's `encrypted_secrets` back-fill arrives. Empty for
            // public rooms and pre-feature invitations.
            //
            // Drop any entry whose version exceeds the room's current
            // version — a malicious inviter could otherwise pad the
            // invitation with unbounded bogus future-version secrets.
            let invitation_secrets: std::collections::HashMap<u32, [u8; 32]> = {
                let current_version = retrieved_state.secrets.current_version;
                room_secrets
                    .into_iter()
                    .filter(|(version, _)| *version <= current_version)
                    .collect()
            };

            // Prepare the member ID for checking
            let member_id: MemberId = authorized_member.member.member_vk.into();

            // Clone self_sk before moving into defer closure, since it's needed later for signing key migration
            let self_sk_for_migration = self_sk.clone();
            // Build the state that goes on the wire in the PUT, BEFORE the
            // defer block (the defer runs asynchronously, so any mutation
            // it makes to ROOMS[owner_vk].room_state can't be observed by
            // the PUT-construction code that follows it).
            //
            // The PUT must include the invitee's join_event so the
            // owner-side contract sees them as an active member
            // immediately — without this, the owner's post_apply_cleanup
            // would prune the freshly-PUT invitee until the next sync
            // delta lands carrying their join_event. See Bug #3 PR B
            // (Ivvor 2026-05-17) and issue #110.
            //
            // We also return the synthesised join_event so the deferred
            // ROOMS mutation can use the BYTE-IDENTICAL message (same
            // timestamp, same signature, same MessageId) — otherwise
            // the local state and the PUT state would each carry a
            // separately-signed join_event with different IDs, leaving
            // the room with two "joined" entries after the sync settles
            // (Codex review of this PR).
            // If the room is at capacity, `build_state_for_put` returns
            // an error so we can short-circuit BEFORE touching local
            // ROOMS state. Pushing the invitee into local state when
            // the PUT can't carry them would leave the user with a
            // "phantom local membership" — UI shows them as a member,
            // but the network never sees the join, and the next
            // sync from the owner silently strips them with no
            // surfaced reason. See HIGH-1 finding on PR #272.
            // Build the invitee's member_info ONCE, before the PUT and
            // before the deferred ROOMS mutation, so both carry a
            // byte-identical entry (the same reuse discipline the
            // synthesised join_event follows). A member who lands in the
            // contract's `members` list with no `member_info` entry
            // renders as "Unknown" to every other peer — the PR #272
            // regression. The entry MUST be self-signed with the
            // invitee's own key; the room contract rejects member_info
            // signed by anyone else.
            //
            // A PRIVATE room's nickname must be encrypted. The room secret
            // normally comes from the invitation itself (`room_secrets`),
            // so the nickname can be sealed right here; `seal_invitee_nickname`
            // also falls back to a blob the owner has already back-filled
            // into the contract. Only if NEITHER source has the secret do
            // we produce NO member_info — rather than fall back to a
            // plaintext `SealedBytes::public` seal, which would leak a
            // cleartext nickname into a private room. `build_member_info_heal`
            // then re-publishes it, properly sealed, on a later GET once the
            // secret has arrived. (The heal runs only on GET, not on the
            // UPDATE that typically delivers the secret — tracked as issue
            // #295.)
            // The room's `max_nickname_size` is a client rule, checked here
            // before the invitee's member_info is signed: over it, the join
            // stops and the invitation dialog returns to the nickname prompt
            // with the reason (freenet/river#703). A name another current
            // member uses is refused the same way. The prompt could not say
            // it: the members are unknown until this GET.
            if let Some(reason) = river_core::room_state::member_info::nickname_refusal(
                preferred_nickname.len(),
                &retrieved_state.configuration.configuration,
            )
            .or_else(|| {
                crate::util::name_collision::join_refusal(
                    &retrieved_state,
                    &owner_vk,
                    &river_core::pq_secrets::held_secrets(
                        &self_sk,
                        &owner_vk,
                        &retrieved_state.secrets,
                        &invitation_secrets,
                    ),
                    &preferred_nickname,
                    member_id,
                )
                .map(str::to_owned)
            }) {
                warn!(
                    "Invitation not completed for room {:?}: {reason}",
                    MemberId::from(owner_vk)
                );
                // Back to the nickname prompt with the reason (not Retry,
                // which would resubmit the same nickname).
                let nickname = preferred_nickname.clone();
                crate::util::defer(move || {
                    crate::components::room_list::receive_invitation_modal::refuse_join_for_nickname(
                        owner_vk, nickname, reason,
                    );
                });
                return Ok(());
            }

            let authorized_member_info: Option<AuthorizedMemberInfo> = {
                // Seal the invitee's nickname against the room secret —
                // taken from the contract state if the owner has already
                // back-filled this member's blob, otherwise from the
                // invitation-provided secret so the nickname lands in the
                // join PUT immediately (no "Unknown member" window).
                let sealed_nickname = crate::room_data::seal_invitee_nickname(
                    &retrieved_state,
                    &self_sk,
                    &owner_vk,
                    &invitation_secrets,
                    &preferred_nickname,
                );
                if sealed_nickname.is_none() {
                    warn!(
                        "Private room secret not available yet — deferring invitee \
                         member_info to the self-heal path"
                    );
                }
                sealed_nickname.map(|preferred_nickname| {
                    AuthorizedMemberInfo::new_with_member_key(
                        MemberInfo {
                            member_id,
                            version: 0,
                            preferred_nickname,
                            deputies: Vec::new(),
                            kem_public_key: river_core::pq_kem::published_kem_public_key(&self_sk),
                        },
                        &self_sk,
                    )
                })
            };

            let (retrieved_state_for_put, synthesised_join_event) = match build_state_for_put(
                retrieved_state.clone(),
                owner_vk,
                &self_sk,
                &authorized_member,
                authorized_member_info.as_ref(),
                get_current_system_time(),
            ) {
                Ok(v) => v,
                Err(err) => {
                    error!(
                        "Cannot complete invitation acceptance for room {:?}: {}",
                        MemberId::from(owner_vk),
                        err
                    );
                    let report = ErrorReport::from_text(LABEL_ROOM_FULL, &err.to_string());
                    let pending_summary = report.summary.clone();
                    crate::util::defer(move || {
                        SYNC_INFO
                            .write()
                            .update_sync_status(&owner_vk, RoomSyncStatus::Error(report));
                    });
                    // Surface failure on PENDING_INVITES so the
                    // existing modal can report it and the user can
                    // dismiss the join — same shape as a PUT failure.
                    crate::util::defer(move || {
                        PENDING_INVITES.with_mut(|pending| {
                            if let Some(join) = pending.map.get_mut(&owner_vk) {
                                join.status = PendingRoomStatus::Error(pending_summary);
                            }
                        });
                    });
                    return Ok(());
                }
            };

            // A name another member uses was refused above, unless the room
            // already holds this member under it. Then the join goes ahead
            // and says so in a toast (freenet/river#1213).
            if let Some(notice) = crate::util::name_collision::join_notice(
                &retrieved_state,
                &owner_vk,
                &invitation_secrets,
                &preferred_nickname,
                member_id,
            ) {
                crate::components::toast::show_toast(notice, None);
            }

            // Rank this identity above every delegate generation IMMEDIATELY,
            // synchronously, before the deferred insert below (freenet/river#527).
            //
            // Accepting an invitation is a deliberate identity choice, so no
            // delegate copy may outrank it. The spawned `migrate_signing_key(..,
            // true)` further down also marks it, but only from inside a task:
            // that leaves a window where ROOMS carries the new identity while
            // the registry still holds a stale rank from an earlier load of the
            // same room (a same-session leave-then-rejoin), and a legacy
            // generation ranked above that stale value would adopt its identity
            // over the one just accepted. `complete_identity_import` marks
            // synchronously for exactly this reason; the two rejoin paths must
            // agree.
            crate::components::app::chat_delegate::mark_identity_source_authoritative(
                owner_vk.to_bytes(),
            );

            // Update the room data
            crate::util::defer(move || {
                ROOMS.with_mut(|rooms| {
                    // Accepting an invitation is an explicit rejoin — clear any
                    // prior leave tombstone for this room so the merge path
                    // doesn't silently filter the room out again later. See
                    // freenet/river#247. Also record the explicit rejoin so the
                    // per-room save overwrites a remote `Tombstone` slot with
                    // `Present` rather than adopting the leave
                    // (freenet/river#345 round-9).
                    rooms.removed_rooms.remove(&owner_vk);
                    crate::components::app::chat_delegate::mark_room_rejoined(owner_vk);

                    // Get the entry for this room
                    let entry = rooms.map.entry(owner_vk);

                    // Check if this is a new entry before inserting
                    let is_new_entry =
                        matches!(entry, std::collections::hash_map::Entry::Vacant(_));

                    // Insert or get the existing room data
                    let room_data = entry.or_insert_with(|| {
                        // Create new room data if it doesn't exist
                        RoomData {
                            owner_vk,
                            room_state: retrieved_state.clone(),
                            self_sk: Some(self_sk.clone()),
                            self_vk: None,
                            contract_key: key,
                            last_read_message_id: None,
                            secrets: std::collections::HashMap::new(),
                            current_secret_version: None,
                            last_secret_rotation: None,
                            key_migrated_to_delegate: false, // Will be checked/migrated on startup
                            self_authorized_member: None,
                            invite_chain: vec![],
                            self_member_info: None,
                            self_nickname: None,
                            previous_contract_key: None,
                            rekey_merge: Default::default(),
                            own_purges: Default::default(),
                            invitation_secrets: std::collections::BTreeMap::new(),
                        }
                    });

                    // Clear previous_contract_key on successful GET — proves migration worked
                    if room_data.previous_contract_key.is_some() {
                        room_data.previous_contract_key = None;
                    }

                    // If the room already existed, merge state and then decide
                    // whether to adopt the invitation's signing key.
                    if !is_new_entry {
                        // Create parameters for merge
                        let params = ChatRoomParametersV1 { owner: owner_vk };

                        // Merge the retrieved state into the existing state
                        // FIRST, so the membership decision below sees the
                        // CANONICAL members (the merge folds in any remote
                        // removal/ban). Judging it from the pre-merge local
                        // snapshot would be stale.
                        //
                        // A refused merge (the retrieved state under a
                        // configuration that does not outrank the held one,
                        // over its bounds) converges through the other
                        // direction; a merge that fails either way keeps the
                        // held state rather than stopping the join.
                        if let Err(e) = crate::room_data::merge_converging(
                            &mut room_data.room_state,
                            &params,
                            &retrieved_state,
                        ) {
                            error!(
                                "Invitation GET: failed to merge state for room {:?}: {}",
                                MemberId::from(owner_vk),
                                e
                            );
                        }

                        // Adopt the invitation's signing key as our per-room
                        // identity ONLY when the key we currently hold is not
                        // already a valid member of this room. Blindly
                        // overwriting `self_sk` orphans a live membership: the
                        // original member entry stays in the room, but the local
                        // user no longer holds its key, so they can never act as
                        // — or remove — it. That is the freenet/river#365
                        // mechanism. The accept-time guard in
                        // `receive_invitation_modal::accept_invitation` already
                        // blocks the user-facing re-accept path; the early
                        // short-circuit at the top of this branch is the
                        // structural backstop that makes the orphaning
                        // impossible regardless of how this GET was triggered.
                        // The owner is implicitly covered (the owner is always a
                        // member of their own room), preserving the previous
                        // "never strip owner privileges" behavior.
                        //
                        // This is judged against the MERGED state (canonical
                        // members), not the stale pre-merge local snapshot: if
                        // the held key was pruned/banned remotely, the merge has
                        // dropped it, so `existing_is_member` is correctly false
                        // and we adopt the fresh invitation key — a genuine
                        // rejoin. Keeping the old `self_sk` while the PUT
                        // publishes the fresh member and `record_invite_credentials`
                        // records the fresh key's credentials would split the
                        // local identity (self_sk vs credentials at different
                        // keys). (Codex review of this PR.)
                        // An identity we cannot name is not a member, so the
                        // fresh invitation key is adopted — the same outcome as a
                        // known-but-non-member key, and the only one that leaves
                        // the room usable.
                        let existing_is_member =
                            room_data.self_verifying_key().is_some_and(|existing_vk| {
                                existing_vk == owner_vk
                                    || room_data
                                        .room_state
                                        .members
                                        .members
                                        .iter()
                                        .any(|m| m.member.member_vk == existing_vk)
                            });
                        if !existing_is_member {
                            room_data.self_sk = Some(self_sk.clone());
                            room_data.self_vk = Some(self_sk.verifying_key());
                            // Reset migration flag so the new key gets migrated
                            room_data.key_migrated_to_delegate = false;
                        }
                    }

                    // Seed the secrets recovered from the invitation so a
                    // brand-new invitee can decrypt the room before the
                    // owner delegate's `encrypted_secrets` back-fill
                    // arrives. `extend` covers both the freshly-inserted
                    // entry and a pre-existing one (a re-accepted invite).
                    // `repopulate_secrets_from_state` below folds these
                    // into the in-memory `secrets` map.
                    room_data
                        .invitation_secrets
                        .extend(invitation_secrets.iter().map(|(k, v)| (*k, *v)));

                    // Decrypt ALL room secret versions if this is a private room
                    let decrypted = room_data.repopulate_secrets_from_state();
                    if room_data.is_private() {
                        info!(
                            "GET response: decrypted {} room secret(s) for member {:?}",
                            decrypted, member_id
                        );
                    }
                    // A DM purge this device signed that the network's winning
                    // envelope omits (published by the sync marked below).
                    let _ = room_data.heal_own_purges();

                    // The invitee's `authorized_member_info` was built once
                    // above, before `build_state_for_put`, and moved into this
                    // closure. Reusing the SAME value here keeps the local
                    // ROOMS state and the PUT payload byte-identical — the
                    // same reuse discipline the synthesised join_event
                    // follows. (Re-sealing here would also be wrong for
                    // private rooms: each seal uses a fresh random nonce, so
                    // a re-built entry would not match the PUT's.)

                    // Store the accepted invitation's credentials for the
                    // rejoin and member-info self-heal paths. `self_nickname`
                    // in particular is what lets the heal restore the user's
                    // chosen nickname when `authorized_member_info` is `None`
                    // (a private room whose secret had not yet arrived to
                    // seal it) — by heal time the join-time `PendingRoomJoin`
                    // is long discarded.
                    room_data.record_invite_credentials(
                        authorized_member.clone(),
                        authorized_member_info.clone(),
                        preferred_nickname.clone(),
                    );
                    // Capture invite chain from current state
                    if let Ok(chain) = room_data.room_state.members.get_invite_chain(
                        &authorized_member,
                        &ChatRoomParametersV1 { owner: owner_vk },
                    ) {
                        room_data.invite_chain = chain;
                    }

                    // Apply membership immediately on invitation acceptance so
                    // that other room members see "X joined the room" right away
                    // (not deferred until the user's first message).
                    //
                    // With no locally-known identity there is no membership to
                    // publish, so this is treated as "already a member" — it
                    // SKIPS the membership block below and nothing else. Do not
                    // early-return here: real work follows this block
                    // (`rebuild_private_actions_state` and the rest of the
                    // accept path) that has nothing to do with the identity.
                    // Unreachable in practice on this path, which assigns
                    // `self_sk` a few lines above.
                    let already_member = match room_data.self_verifying_key() {
                        None => true,
                        Some(self_vk) => {
                            self_vk == owner_vk
                                || room_data
                                    .room_state
                                    .members
                                    .members
                                    .iter()
                                    .any(|m| m.member.member_vk == self_vk)
                        }
                    };

                    if !already_member {
                        // Add member + any missing invite chain members
                        let current_member_ids: std::collections::HashSet<_> = room_data
                            .room_state
                            .members
                            .members
                            .iter()
                            .map(|m| m.member.id())
                            .collect();

                        room_data
                            .room_state
                            .members
                            .members
                            .push(authorized_member.clone());
                        for chain_member in &room_data.invite_chain {
                            if !current_member_ids.contains(&chain_member.member.id()) {
                                room_data
                                    .room_state
                                    .members
                                    .members
                                    .push(chain_member.clone());
                            }
                        }

                        // Add member info. Skipped only when the private-room
                        // secret was unavailable to seal the nickname (see the
                        // build above); the self-heal restores it, properly
                        // sealed, once the secret arrives.
                        if let Some(member_info) = authorized_member_info {
                            room_data
                                .room_state
                                .member_info
                                .member_info
                                .push(member_info);
                        }

                        // Append the same join_event we already injected into
                        // the PUT payload (see `build_state_for_put`). Reusing
                        // the exact `AuthorizedMessageV1` — same timestamp,
                        // same signature, same MessageId — is critical: if we
                        // signed a NEW join_event here with a fresh timestamp,
                        // the local state and the PUT state would each carry a
                        // separately-IDed "joined" entry, and the room would
                        // surface two join events for a single acceptance once
                        // the network state syncs back. See Codex review of
                        // PR #272.
                        add_synthesised_join_event(
                            &mut room_data.room_state,
                            synthesised_join_event.clone(),
                        );
                    }

                    // Rebuild actions_state from action messages (edit, delete, reaction)
                    // This is needed because actions_state is #[serde(skip)] and not serialized
                    if room_data.is_private() {
                        // Re-derive with decrypted private action payloads (#310).
                        room_data.rebuild_private_actions_state();
                    } else {
                        // Public room - rebuild from public action messages
                        room_data.room_state.recent_messages.rebuild_actions_state();
                    }
                });
            });

            // Make sure SYNC_INFO is properly set up for this room
            crate::util::defer(move || {
                SYNC_INFO.with_mut(|sync_info| {
                    sync_info.register_new_room(owner_vk);
                    // Set to Subscribing — will become Subscribed when handle_put_response()
                    // in put_response.rs processes the PUT reply
                    sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Subscribing);
                });
            });

            // PUT the contract with bundled WASM + subscribe in one request.
            // This registers the contract code and parameters with the local node,
            // which is required for subsequent UPDATEs (sending messages) to succeed.
            // Without this PUT, the node has the state but not the contract code,
            // causing all UPDATEs to fail with "missing contract parameters".
            let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
            let parameters = ChatRoomParametersV1 { owner: owner_vk };
            let params_bytes = to_cbor_vec(&parameters);
            let parameters = Parameters::from(params_bytes);

            let contract_container = ContractContainer::from(ContractWasmAPIVersion::V1(
                WrappedContract::new(Arc::new(contract_code), parameters),
            ));

            let put_bytes = crate::util::whole_state_put_bytes(&owner_vk, &retrieved_state_for_put);

            let put_result = if let Err(e) = &put_bytes {
                error!(
                    "Not PUTting invited room {:?}: {e}",
                    MemberId::from(owner_vk)
                );
                Err(ErrorReport::new(
                    LABEL_INVALID_OPERATION,
                    "Couldn't publish this room: its state could not be normalized",
                    e.clone(),
                ))
            } else if let Some(web_api) = WEB_API.write().as_mut() {
                let put_request = ContractRequest::Put {
                    contract: contract_container,
                    state: WrappedState::new(put_bytes.expect("checked above")),
                    related_contracts: Default::default(),
                    subscribe: true,
                    blocking_subscribe: false,
                };
                match web_api.send(ClientRequest::ContractOp(put_request)).await {
                    Ok(_) => {
                        info!(
                            "Sent PUT+subscribe for invited room {:?}",
                            MemberId::from(owner_vk)
                        );
                        Ok(())
                    }
                    Err(e) => {
                        error!(
                            "Failed to PUT contract for invited room {:?}: {}",
                            MemberId::from(owner_vk),
                            e
                        );
                        Err(ErrorReport::from_client_error_during(
                            "Couldn't publish this room",
                            &e,
                        ))
                    }
                }
            } else {
                Err(ErrorReport::new(
                    LABEL_DISCONNECTED,
                    "Couldn't publish this room: not connected to your Freenet node",
                    "WebAPI not available",
                ))
            };

            if let Err(report) = put_result {
                // The state that was to be PUT is the baseline, so a message
                // posted meanwhile is marked as not sent.
                let put_state = retrieved_state_for_put.clone();
                crate::util::defer(move || {
                    SYNC_INFO.with_mut(|sync_info| {
                        sync_info.update_last_synced_state(&owner_vk, &put_state);
                        sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Error(report));
                    });
                });
                // Reset invite status so the normal retry flow can pick it up
                crate::util::defer(move || {
                    PENDING_INVITES.with_mut(|pending_invites| {
                        if let Some(join) = pending_invites.map.get_mut(&owner_vk) {
                            join.status = PendingRoomStatus::PendingSubscription;
                        }
                    });
                });
            } else {
                // PUT was sent successfully — proceed with UI updates and key migration.
                // Subscription confirmation happens when handle_put_response() in
                // put_response.rs processes the reply from the node.

                // Mark initial sync complete for notifications
                crate::util::defer(move || {
                    mark_initial_sync_complete(&owner_vk);
                });

                // The PUT subscribes. If neither its PutResponse nor a
                // SubscribeResponse ever arrives, the room stays Subscribing
                // and nothing else runs a pass, so a message posted meanwhile
                // would never be sent: arm this PUT's own timeout pass, as
                // loaded rooms do. Deferred after the Subscribing write above.
                // The PUT carried `retrieved_state_for_put`: that is what the
                // network will hold, and the baseline a message posted before
                // any reply is told apart from.
                let put_state = retrieved_state_for_put.clone();
                crate::util::defer(move || {
                    crate::components::app::sync_info::invite_put_sent(owner_vk, put_state);
                });

                crate::util::defer(move || finish_invite_join(owner_vk));

                {
                    // Migrate the signing key to delegate for this new room
                    let signing_key_clone = self_sk_for_migration.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        let room_key = owner_vk.to_bytes();
                        let result =
                            // AUTHORITATIVE: accepting an invitation chooses this
                            // room's identity now (freenet/river#414 P1).
                            crate::signing::migrate_signing_key(room_key, &signing_key_clone, true)
                                .await;
                        if result != crate::signing::MigrationResult::Failed {
                            // Must defer signal mutations from spawn_local to
                            // avoid RefCell already borrowed panics in Dioxus runtime
                            crate::util::defer(move || {
                                let mut sanitized = false;
                                ROOMS.with_mut(|rooms| {
                                    if let Some(room_data) = rooms.map.get_mut(&owner_vk) {
                                        // Only mark migrated for the identity that
                                        // actually completed: an overwrite may have
                                        // replaced `self_sk` while this migration ran,
                                        // and marking the room migrated for a
                                        // superseded key would strand the new identity
                                        // (freenet/river#414).
                                        if room_data.self_verifying_key()
                                            != Some(signing_key_clone.verifying_key())
                                        {
                                            return;
                                        }
                                        room_data.key_migrated_to_delegate = true;
                                        let params = river_core::room_state::ChatRoomParametersV1 {
                                            owner: owner_vk,
                                        };
                                        let removed = crate::signing::remove_unverifiable_messages(
                                            &mut room_data.room_state,
                                            &params,
                                        );
                                        sanitized = removed > 0;
                                        info!("Signing key migrated to delegate for new room");
                                    }
                                });
                                if sanitized {
                                    crate::components::app::mark_needs_sync(owner_vk);
                                }
                            });
                        }
                    });

                    // Mark room as needing sync so it gets saved to delegate storage
                    // and the membership + join event get published to the contract.
                    crate::components::app::mark_needs_sync(owner_vk);
                }
            }
        } else if is_existing_room {
            // Backward-probe recovery (freenet/river#292, Task 3).
            //
            // The current contract key is always authoritative. If THIS
            // GET — for the room's CURRENT contract key — came back with
            // no real state (a default `ChatRoomStateV1` whose
            // configuration signature does not verify against the
            // owner), the room may be stranded under an older
            // room-contract generation. Probe the legacy keys
            // newest-to-oldest before doing anything else.
            //
            // We gate strictly on "current key" so we never probe in
            // response to a GET that was itself for a legacy/pointer
            // contract. `deliver_probe_response` already short-circuited
            // legacy-key responses at the top of this function; the
            // explicit equality check here is defence-in-depth.
            let retrieved_state: ChatRoomStateV1 = from_cbor_slice::<ChatRoomStateV1>(&state);

            let is_current_key = key.id() == owner_vk_to_contract_key(&owner_vk).id();
            let retrieved_has_real_state = retrieved_state
                .configuration
                .verify_signature(&owner_vk)
                .is_ok();

            // Does this answer the code-free subscribe GET `process_rooms`
            // sent instead of a PUT (freenet/river#757)? If it came back
            // without real state, the room has to be re-seeded with a PUT:
            // recorded here so every later attempt PUTs, whatever the backward
            // probe below then does. A synchronous write, not `defer`red: the
            // answer is needed now, and this runs in the synchronizer's message
            // loop, which already writes SYNC_INFO synchronously in
            // `process_rooms` and the error arm.
            let completes_subscribe_get = is_current_key
                && SYNC_INFO.with_mut(|sync_info| {
                    if retrieved_has_real_state {
                        sync_info.take_subscribe_get(&owner_vk)
                    } else {
                        sync_info.subscribe_get_found_nothing(&owner_vk)
                    }
                });

            if is_current_key && !retrieved_has_real_state {
                info!(
                    "Current contract key for room {:?} returned empty/default state — \
                     starting backward probe (freenet/river#292)",
                    MemberId::from(owner_vk)
                );
                // Capture the device's local snapshot now and hand it to the
                // probe. It is moved into the probe driver so the probe can both
                // CRDT-merge it with any recovered state and use it for the
                // last-resort seed — without a fallible signal read at
                // probe-completion time.
                let local_snapshot = ROOMS
                    .read()
                    .map
                    .get(&owner_vk)
                    .map(|rd| rd.room_state.clone())
                    .unwrap_or_default();
                if start_backward_probe(owner_vk, local_snapshot).await {
                    // A probe is in flight. It is responsible for either
                    // recovering stranded state (CRDT-merge + PUT-forward)
                    // or, on full exhaustion, seeding the current key with
                    // the local snapshot. Do NOT seed here — that would
                    // race the probe and re-introduce the stale state
                    // this whole mechanism exists to avoid.
                    return Ok(());
                }
                // `false` => no legacy generations exist. There is
                // nothing to recover, so fall through to the normal
                // path, which seeds the current key with the local
                // snapshot (the genuine last resort).
                info!(
                    "No legacy generations for room {:?} — falling through to seed current key",
                    MemberId::from(owner_vk)
                );
                if completes_subscribe_get {
                    // The subscribe GET reached the contract but found no real
                    // state, and there is nothing older to recover. Seed it
                    // with the local snapshot, as the PUT the GET replaced
                    // would have (freenet/river#757).
                    request_seed_put(owner_vk);
                    return Ok(());
                }
            }

            // Imported rooms use GET-first because their default state has an
            // invalid configuration signature. After merging the retrieved state,
            // we need to PUT+subscribe with the valid state.
            let needs_put_subscribe = ROOMS
                .read()
                .map
                .get(&owner_vk)
                .is_some_and(|rd| rd.is_awaiting_initial_sync())
                && SYNC_INFO
                    .read()
                    .get_sync_status(&owner_vk)
                    .is_some_and(|s| *s == RoomSyncStatus::Subscribing);

            info!(
                "Processing GET response for existing room (needs_put_subscribe={})",
                needs_put_subscribe
            );
            // Member-info self-heal — remediation for the PR #272 stranding.
            // If the freshly-GET'd canonical state shows us in `members`
            // with no matching `member_info` entry, every other peer
            // renders us as "Unknown". Detect it from the raw network
            // state and re-publish our own self-signed member_info.
            // Idempotent: once the entry lands, later GETs no longer see
            // the stranding and the heal stops firing.
            // (`retrieved_state` was parsed above by the #292 backward-
            // probe logic.)
            let member_info_heal: Option<AuthorizedMemberInfo> = ROOMS
                .read()
                .map
                .get(&owner_vk)
                .and_then(|rd| rd.build_member_info_heal(&retrieved_state));

            // For an imported room the heal must ride along in the PUT
            // below: a standalone UPDATE sent before that PUT registers
            // the contract code with the local node would be rejected
            // ("missing contract parameters"). An already-subscribed room
            // has no PUT, so its heal goes out as a standalone UPDATE
            // further down.
            // The network's state, kept as the sync baseline when this GET
            // completes a subscribe (freenet/river#757). Cloned only then.
            let subscribe_get_baseline = completes_subscribe_get.then(|| retrieved_state.clone());

            let mut retrieved_state_for_put = retrieved_state.clone();
            if needs_put_subscribe {
                if let Some(heal) = &member_info_heal {
                    retrieved_state_for_put
                        .member_info
                        .member_info
                        .push(heal.clone());
                }
            }

            crate::util::defer(move || {
                let purges_healed = ROOMS.with_mut(|rooms| {
                    let Some(room_data) = rooms.map.get_mut(&owner_vk) else {
                        return false;
                    };
                    {
                        let params = ChatRoomParametersV1 { owner: owner_vk };

                        // Note: we intentionally do NOT record receive times here.
                        // GET responses don't reflect real-time message arrival —
                        // we don't know when these messages actually propagated
                        // to our node. Only subscription UPDATE notifications
                        // capture the true arrival moment.

                        if room_data.is_awaiting_initial_sync() {
                            // Imported rooms have a placeholder default state
                            // whose configuration is not signed by the owner.
                            // A merge would now adopt the network's
                            // configuration (freenet/river#703), but the
                            // placeholder holds nothing worth keeping, so the
                            // state is replaced wholesale.
                            info!(
                                "Replacing placeholder state for imported room {:?} with network state",
                                MemberId::from(owner_vk)
                            );
                            // Note: for an imported room the member-info heal
                            // entry was folded into `retrieved_state_for_put`
                            // (the PUT payload), NOT into `retrieved_state`.
                            // So this local `room_state` briefly lacks the
                            // heal entry — self renders as "Unknown" locally
                            // until the post-PUT subscription delivers the
                            // network state back. Transient and self-healing.
                            room_data.room_state = retrieved_state;
                            room_data.capture_self_membership_data(&params);
                            // #251: a refresh/suspension GET on an imported room
                            // may be the first state arrival carrying our
                            // encrypted_secrets back-fill. The wholesale
                            // `room_state = retrieved_state` above does NOT
                            // touch the in-memory `secrets` HashMap (that's a
                            // separate #[serde(skip)] field on `RoomData`), so
                            // any stale entries from a previous state would
                            // linger; repopulate decrypts whatever versions
                            // the new state carries for us, and the contains-
                            // key guard inside the helper makes lingering
                            // entries from a prior state harmless.
                            let _ = room_data.repopulate_secrets_from_state();
                            // A DM purge this device signed that the network's
                            // winning envelope omits.
                            room_data.heal_own_purges()
                        } else {
                            match crate::room_data::merge_converging(
                                &mut room_data.room_state,
                                &params,
                                &retrieved_state,
                            ) {
                                Ok(_) => {
                                    info!(
                                        "Successfully merged refreshed state for room {:?}",
                                        MemberId::from(owner_vk)
                                    );
                                    room_data.capture_self_membership_data(&params);
                                    // #251: the refresh/suspension GET may be
                                    // the first response carrying a
                                    // newly-back-filled or newly-rotated
                                    // encrypted_secrets blob for us. Without
                                    // this, the in-memory `secrets` map stays
                                    // stale until the next subscription update.
                                    let _ = room_data.repopulate_secrets_from_state();
                                    // A DM purge this device signed that the
                                    // network's winning envelope omits.
                                    room_data.heal_own_purges()
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to merge refreshed state for room {:?}: {}",
                                        MemberId::from(owner_vk),
                                        e
                                    );
                                    false
                                }
                            }
                        }
                    }
                });
                if purges_healed {
                    crate::components::app::mark_needs_sync(owner_vk);
                }
            });

            // Send the member-info self-heal as a standalone UPDATE — but
            // ONLY for an already-subscribed room. For an imported room
            // (`needs_put_subscribe`) the heal was folded into the PUT
            // payload above instead; sending an UPDATE before that PUT
            // registers the contract code locally would drop it. A
            // dedicated member_info-only delta is used here rather than
            // the normal last_synced_state diff path, which can believe
            // the entry is already synced when the network never received
            // it. The delta is self-signed and idempotent, so re-sending
            // it is harmless if it raced another heal.
            //
            // The heal is NOT written into the local `room_state` here,
            // so self renders as "Unknown" locally until the subscription
            // notification echoes this UPDATE back — the same benign,
            // self-resolving transient as the imported-room path above.
            if !needs_put_subscribe {
                if let Some(heal_info) = member_info_heal {
                    let heal_delta = ChatRoomStateV1Delta {
                        member_info: Some(vec![heal_info]),
                        ..Default::default()
                    };
                    let update_request = ContractRequest::Update {
                        key,
                        data: UpdateData::Delta(to_cbor_vec(&heal_delta).into()),
                    };
                    if let Some(web_api) = WEB_API.write().as_mut() {
                        match web_api
                            .send(ClientRequest::ContractOp(update_request))
                            .await
                        {
                            Ok(_) => info!(
                                "Sent member_info self-heal UPDATE for room {:?}",
                                MemberId::from(owner_vk)
                            ),
                            Err(e) => warn!(
                                "Failed to send member_info self-heal for room {:?}: {}",
                                MemberId::from(owner_vk),
                                e
                            ),
                        }
                    } else {
                        // No socket — the heal is dropped. Harmless: it is
                        // idempotent and re-evaluated on the next GET, but
                        // log it so a stranded user isn't a silent mystery.
                        warn!(
                            "WebAPI not available — member_info self-heal for room \
                             {:?} skipped, will retry on the next GET",
                            MemberId::from(owner_vk)
                        );
                    }
                }
            }

            if needs_put_subscribe {
                // This is an imported room that just received its first real state via
                // GET. Now PUT the valid state with subscribe=true to register the
                // contract code and establish a subscription.
                //
                // Note: we PUT `retrieved_state_for_put` (the raw GET response), not the
                // merged ROOMS state, because the deferred merge (above) hasn't run yet
                // (setTimeout(0)). This is correct — the local default state has no useful
                // data to contribute, so the network state IS the valid state.
                info!(
                    "Imported room {:?} received state via GET, now PUTting with subscribe",
                    MemberId::from(owner_vk)
                );

                let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
                let parameters = ChatRoomParametersV1 { owner: owner_vk };
                let params_bytes = to_cbor_vec(&parameters);
                let parameters = Parameters::from(params_bytes);

                let contract_container = ContractContainer::from(ContractWasmAPIVersion::V1(
                    WrappedContract::new(Arc::new(contract_code), parameters),
                ));

                let put_bytes =
                    crate::util::whole_state_put_bytes(&owner_vk, &retrieved_state_for_put);

                let put_succeeded = if let Err(e) = &put_bytes {
                    error!(
                        "Not PUTting imported room {:?}: {e}",
                        MemberId::from(owner_vk)
                    );
                    false
                } else if let Some(web_api) = WEB_API.write().as_mut() {
                    let put_request = ContractRequest::Put {
                        contract: contract_container,
                        state: WrappedState::new(put_bytes.expect("checked above")),
                        related_contracts: Default::default(),
                        subscribe: true,
                        blocking_subscribe: false,
                    };
                    match web_api.send(ClientRequest::ContractOp(put_request)).await {
                        Ok(_) => {
                            info!(
                                "Sent PUT+subscribe for imported room {:?}",
                                MemberId::from(owner_vk)
                            );
                            // This PUT subscribes: arm its own timeout pass.
                            crate::util::defer(move || {
                                crate::components::app::sync_info::subscribe_request_sent(owner_vk);
                            });
                            true
                        }
                        Err(e) => {
                            error!(
                                "Failed to PUT contract for imported room {:?}: {}",
                                MemberId::from(owner_vk),
                                e
                            );
                            // Reset to Disconnected so the retry loop can pick it up.
                            // After GET+merge the state is valid, so the next attempt
                            // will take the normal PUT path (is_awaiting_initial_sync
                            // returns false once config has a valid owner signature).
                            crate::util::defer(move || {
                                SYNC_INFO.with_mut(|sync_info| {
                                    sync_info.update_sync_status(
                                        &owner_vk,
                                        RoomSyncStatus::Disconnected,
                                    );
                                });
                            });
                            false
                        }
                    }
                } else {
                    false
                };

                if put_succeeded {
                    // Trigger signing key migration now that we have valid state
                    let self_sk_opt: Option<ed25519_dalek::SigningKey> = {
                        let rooms = ROOMS.read();
                        rooms.map.get(&owner_vk).and_then(|rd| rd.self_sk.clone())
                    };
                    if let Some(self_sk) = self_sk_opt {
                        wasm_bindgen_futures::spawn_local(async move {
                            let room_key = owner_vk.to_bytes();
                            let result =
                                // HYDRATION: re-migrating the already-stored
                                // `self_sk` read from ROOMS after the imported
                                // room's GET-first sync — NOT a new identity
                                // choice, so it must not override the registry and
                                // is discarded if superseded (freenet/river#414 P1).
                                crate::signing::migrate_signing_key(room_key, &self_sk, false)
                                    .await;
                            if result != crate::signing::MigrationResult::Failed {
                                let migrated_key = self_sk.clone();
                                crate::util::defer(move || {
                                    ROOMS.with_mut(|rooms| {
                                        if let Some(room_data) = rooms.map.get_mut(&owner_vk) {
                                            // Only mark migrated for the identity that
                                            // actually completed: an overwrite may have
                                            // replaced `self_sk` while this migration ran,
                                            // and marking the room migrated + sanitizing
                                            // for a superseded key would strand the new
                                            // identity (freenet/river#414, round-10 P2 —
                                            // the guard the other 3 callbacks already have).
                                            if room_data.self_verifying_key()
                                                != Some(migrated_key.verifying_key())
                                            {
                                                return;
                                            }
                                            room_data.key_migrated_to_delegate = true;
                                            let params = ChatRoomParametersV1 { owner: owner_vk };
                                            let removed =
                                                crate::signing::remove_unverifiable_messages(
                                                    &mut room_data.room_state,
                                                    &params,
                                                );
                                            if removed > 0 {
                                                crate::components::app::mark_needs_sync(owner_vk);
                                            }
                                        }
                                    });
                                });
                            }
                        });
                    }

                    // Persist merged state to delegate and mark sync complete
                    crate::components::app::mark_needs_sync(owner_vk);
                    crate::util::defer(move || {
                        mark_initial_sync_complete(&owner_vk);
                    });
                }
            } else if let Some(network_state) = subscribe_get_baseline {
                // This GET was the room's subscribe (freenet/river#757): the
                // node registered the subscription and cached the contract
                // code, and the network's state is merged above. Run AFTER that
                // merge (`defer` is FIFO) so the comparison sees merged state.
                crate::util::defer(move || {
                    complete_subscribe_get(owner_vk, network_state);
                });
            } else {
                // Normal refresh — already subscribed, just update sync info
                // Also requests a sync pass for a change held back while the room
                // was subscribing (the first message of a fresh join).
                crate::util::defer(move || {
                    crate::components::app::sync_info::mark_room_subscribed(owner_vk);
                });
            }
        }
    }

    Ok(())
}

/// Finish a code-free subscribe GET (freenet/river#757) once its state has
/// been merged into `ROOMS`.
///
/// The baseline becomes the network's state, not the merged one, the same rule
/// `update_room_state` follows: whatever this device holds that the network
/// did not (messages sent while offline, a member-info edit that never landed)
/// then shows up in `needs_to_send_update` as a delta and goes out as an
/// `Update`. That is what the full-state PUT used to deliver as a side effect,
/// for a fraction of the bytes. `mark_needs_sync` drives that `ProcessRooms`;
/// when local and network state already agree, nothing is sent.
fn complete_subscribe_get(owner_vk: ed25519_dalek::VerifyingKey, network_state: ChatRoomStateV1) {
    SYNC_INFO.with_mut(|sync_info| {
        sync_info.update_last_synced_state(&owner_vk, &network_state);
    });
    crate::components::app::sync_info::mark_room_subscribed(owner_vk);
    let local_ahead = match ROOMS.try_read() {
        Ok(rooms) => rooms
            .map
            .get(&owner_vk)
            .is_some_and(|rd| local_state_ahead(&rd.room_state, &network_state, &owner_vk)),
        // Unreadable: assume it differs. A spurious sync computes an empty
        // delta and sends nothing.
        Err(_) => true,
    };
    if local_ahead {
        info!(
            "Room {:?} holds state the network lacks — pushing it as a delta",
            MemberId::from(owner_vk)
        );
        crate::components::app::mark_needs_sync(owner_vk);
    }
}

/// Whether `local` holds anything `network` lacks, i.e. whether
/// `process_rooms` would send an update against a `network` baseline.
///
/// Asked exactly that way rather than with `!=`: state equality also compares
/// `actions_state`, which is rebuilt locally and never on a decoded network
/// state, so `!=` would flag every room with an edit or reaction.
pub(crate) fn local_state_ahead(
    local: &ChatRoomStateV1,
    network: &ChatRoomStateV1,
    owner_vk: &ed25519_dalek::VerifyingKey,
) -> bool {
    let params = ChatRoomParametersV1 { owner: *owner_vk };
    // With a baseline only a delta is computed, which cannot fail.
    matches!(
        compute_update_data(local, Some(network), &params),
        Ok(Some(_))
    )
}

/// Re-seed `owner_vk`'s room with a full PUT after its code-free subscribe GET
/// found nothing (freenet/river#757). The caller has already flagged the room
/// `needs_seed_put`; resetting it to `Disconnected` and running `ProcessRooms`
/// now sends that PUT through the one path that owns it, instead of waiting
/// for the subscription timeout.
pub(crate) fn request_seed_put(owner_vk: ed25519_dalek::VerifyingKey) {
    info!(
        "Room {:?} not found on the network — re-seeding it with a PUT",
        MemberId::from(owner_vk)
    );
    SYNC_INFO.with_mut(|sync_info| {
        sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Disconnected);
    });
    let tx = crate::components::app::SYNCHRONIZER
        .read()
        .get_message_sender();
    if let Err(e) = tx.unbounded_send(
        crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage::ProcessRooms,
    ) {
        // The subscription-timeout backstop still retries it, with a PUT.
        error!("Failed to request a re-seed PUT: {}", e);
    }
}

/// A GET came back `NotFound`: no peer holds the contract
/// (freenet/river#757).
///
/// * A backward-probe hop: the legacy generation answered that it holds
///   nothing, so the walk advances now instead of after its watchdog.
/// * A room whose code-free subscribe GET is outstanding re-seeds with a PUT.
///   If the room still owes a re-key merge (`rekey_merge.owed` is set,
///   freenet/river#769), the older keys are merged in first, so the seed is
///   not just this device's snapshot.
/// * An imported room still holding its placeholder probes the older
///   generations (freenet/river#292), as an empty `GetResponse` already did:
///   a room imported after a re-key may live only under an older key.
///
/// * A pending invitation waiting on its GET retries it after a backoff,
///   within a bounded GET budget, then shows an error (`schedule_invite_retry`).
///
/// Every other GET (a refresh) ignores a `NotFound` and lets its own timeout
/// handle it.
pub async fn handle_get_not_found(instance_id: ContractInstanceId) {
    // A pointer record not found is no signal (freenet/river#580); the next
    // check asks again.
    if crate::components::app::freenet_api::generation_watch::is_watched(&instance_id) {
        info!("generation watch: pointer {instance_id} not found");
        return;
    }
    if crate::short_resolve::deliver_not_found(&instance_id) {
        return;
    }
    // Offered to the dialog's lookup and the read-only viewer alike (see
    // `handle_get_response`).
    let preview_took = crate::invite_preview::deliver_not_found(&instance_id);
    if crate::public_room::deliver_not_found(&instance_id) || preview_took {
        return;
    }
    if crate::discover_index::deliver_not_found(&instance_id) {
        return;
    }
    if deliver_probe_absent(instance_id).await {
        return;
    }
    let Some(owner_vk) = SYNC_INFO.read().get_owner_vk_for_instance_id(&instance_id) else {
        info!("NotFound for unrecognised contract {}", instance_id);
        return;
    };
    // Fallible: a contended ROOMS must not panic this handler. Unreadable,
    // the room is treated as owing nothing, which seeds what this device holds
    // (the pre-#769 behaviour); a merge still owed stays marked and runs from
    // the subscribe sweep.
    let room = match ROOMS.try_read() {
        Ok(rooms) => rooms.map.get(&owner_vk).map(|rd| {
            (
                rd.room_state.clone(),
                crate::components::app::freenet_api::room_synchronizer::owed_rekey_merge(rd),
                rd.is_awaiting_initial_sync(),
            )
        }),
        Err(_) => {
            warn!("ROOMS busy while handling a NotFound — treating the room as owing no merge");
            None
        }
    };
    let answers_subscribe_get =
        SYNC_INFO.with_mut(|sync_info| sync_info.subscribe_get_found_nothing(&owner_vk));
    let (snapshot, owed_merge, placeholder) = match room {
        Some((state, owed, placeholder)) => (state, owed, placeholder),
        None => (ChatRoomStateV1::default(), None, false),
    };
    // An accepted invitation whose GET is outstanding. Unreadable counts as
    // not waiting; the invite's timeout backstop still retries it.
    let invite_awaiting_get = PENDING_INVITES.try_read().is_ok_and(|pending| {
        pending
            .map
            .get(&owner_vk)
            .is_some_and(|join| matches!(join.status, PendingRoomStatus::Subscribing))
    });
    match not_found_action(
        answers_subscribe_get,
        owed_merge,
        placeholder,
        invite_awaiting_get,
    ) {
        NotFoundAction::RetryInvite => schedule_invite_retry(owner_vk),
        NotFoundAction::MergeThenSeed(owed) => {
            // The merge seeds the room once it has folded the older keys in.
            // If it already ran on this load, seed what we hold.
            if start_rekey_merge(owner_vk, owed, snapshot, true).await
                == RekeyStart::AlreadyAttempted
            {
                request_seed_put(owner_vk);
            }
        }
        NotFoundAction::Seed => request_seed_put(owner_vk),
        NotFoundAction::ProbePlaceholder => {
            // Once per load: the #290 retries re-GET the room up to ten times,
            // and walking every generation on each would stretch them out.
            let first = PLACEHOLDER_PROBED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(owner_vk);
            if first {
                info!(
                    "NotFound for imported room {:?} — probing older room-contract generations",
                    MemberId::from(owner_vk)
                );
                start_backward_probe(owner_vk, snapshot).await;
            }
        }
        NotFoundAction::Ignore => info!(
            "NotFound for room {:?} with no subscribe GET outstanding — ignoring",
            MemberId::from(owner_vk)
        ),
    }
}

/// Imported rooms whose `NotFound` has already started a probe of the older
/// generations on this page load.
static PLACEHOLDER_PROBED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<ed25519_dalek::VerifyingKey>>,
> = std::sync::LazyLock::new(Default::default);

/// What a `NotFound` for a room's current key leads to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotFoundAction {
    /// The answered subscribe GET's room still owes a re-key merge from this
    /// older generation: merge it in, then seed (freenet/river#769).
    MergeThenSeed(Vec<ContractInstanceId>),
    /// The answered subscribe GET's room owes nothing: seed it with what this
    /// device holds (freenet/river#757).
    Seed,
    /// An imported room still holding its placeholder: probe the older
    /// generations, where it may be all there is (freenet/river#292).
    ProbePlaceholder,
    /// An accepted invitation's GET found nothing: GET it again after
    /// `invite_not_found_retry_delay_ms`. A just-created room is often not
    /// yet findable from the invitee's node, and nothing else re-runs the
    /// invite pass on a fresh profile.
    RetryInvite,
    /// Any other GET: its own timeout handles it.
    Ignore,
}

pub(crate) fn not_found_action(
    answers_subscribe_get: bool,
    owed_merge: Option<Vec<ContractInstanceId>>,
    placeholder: bool,
    invite_awaiting_get: bool,
) -> NotFoundAction {
    match (answers_subscribe_get, owed_merge, placeholder) {
        (true, Some(owed), _) => NotFoundAction::MergeThenSeed(owed),
        (true, None, _) => NotFoundAction::Seed,
        (false, _, _) if invite_awaiting_get => NotFoundAction::RetryInvite,
        (false, _, true) => NotFoundAction::ProbePlaceholder,
        (false, _, false) => NotFoundAction::Ignore,
    }
}

/// How long an invitation waits before re-GETting a room that came back
/// `NotFound`: `POST_PUT_DELAY_MS` doubled per retry, capped at
/// `REPUT_DELAY_MS`, so an absent room costs at most one GET per 20 s.
pub(crate) fn invite_not_found_retry_delay_ms(retry_count: u32) -> u64 {
    use crate::components::app::freenet_api::constants::{POST_PUT_DELAY_MS, REPUT_DELAY_MS};
    POST_PUT_DELAY_MS
        .saturating_mul(1u64 << retry_count.min(16))
        .min(REPUT_DELAY_MS)
}

/// An invitation's GET found nothing. Within its GET budget, put it back to
/// `PendingSubscription` after a backoff and run `ProcessRooms`, which sends
/// the GET again; past the budget, show an error (`PendingRoomJoin::on_not_found`).
/// Without this the invite stayed `Subscribing` until something else ran
/// `process_rooms` past `INVITATION_TIMEOUT_MS`, which on a fresh profile
/// nothing does.
///
/// A `NotFound` carries no request id, so it cannot be tied to the GET it
/// answers. After the 91 s stuck check has re-sent, a late `NotFound` for
/// the older GET is taken as the newer one's and can queue another GET while
/// the newer is still in flight. Every GET is charged to the same budget, so
/// that case still sends at most `MAX_AUTO_INVITE_GETS` (7) GETs per
/// invitation within `INVITE_GIVE_UP_MS` (180 s) of the first; the
/// slow-`NotFound` cases of `the_get_budget_holds_at_any_not_found_latency`
/// run exactly this.
fn schedule_invite_retry(owner_vk: ed25519_dalek::VerifyingKey) {
    let tx = crate::components::app::SYNCHRONIZER
        .read()
        .get_message_sender();
    crate::util::defer(move || {
        let step = PENDING_INVITES.with_mut(|pending| {
            invite_not_found_step(
                pending,
                owner_vk,
                crate::components::app::sync_info::now_ms(),
            )
        });
        match step {
            InviteNotFoundStep::RetryAfter {
                delay_ms,
                generation,
            } => {
                info!(
                    "NotFound for invited room {:?} — retrying its GET in {} ms",
                    MemberId::from(owner_vk),
                    delay_ms
                );
                crate::util::safe_spawn_local(async move {
                    crate::util::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    crate::util::defer(move || {
                        let fired = PENDING_INVITES.with_mut(|pending| {
                            fire_invite_retry(
                                pending,
                                owner_vk,
                                generation,
                                crate::components::app::sync_info::now_ms(),
                                &tx,
                            )
                        });
                        if fired {
                            SYNC_INFO.with_mut(|sync_info| {
                                sync_info
                                    .update_sync_status(&owner_vk, RoomSyncStatus::Disconnected);
                            });
                        }
                    });
                });
            }
            InviteNotFoundStep::GaveUp => warn!(
                "Invited room {:?} still not found after its retries — showing an error",
                MemberId::from(owner_vk)
            ),
            InviteNotFoundStep::NotWaiting => {}
        }
    });
}

/// The decision half of `schedule_invite_retry`: what a NotFound does to the
/// invitation for `owner_vk`, using the backoff for its retry count.
pub(crate) fn invite_not_found_step(
    pending: &mut crate::invites::PendingInvites,
    owner_vk: ed25519_dalek::VerifyingKey,
    now: f64,
) -> InviteNotFoundStep {
    match pending.map.get_mut(&owner_vk) {
        Some(join) => {
            let delay = invite_not_found_retry_delay_ms(join.retry_count);
            join.on_not_found(now, delay)
        }
        None => InviteNotFoundStep::NotWaiting,
    }
}

/// A NotFound retry timer for `generation` fired: re-queue the invitation if
/// it still waits on that GET, and ask the synchronizer to send it. Returns
/// whether it did; a stale timer is a no-op and sends nothing.
pub(crate) fn fire_invite_retry(
    pending: &mut crate::invites::PendingInvites,
    owner_vk: ed25519_dalek::VerifyingKey,
    generation: u64,
    now: f64,
    tx: &futures::channel::mpsc::UnboundedSender<
        crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage,
    >,
) -> bool {
    let fired = pending
        .map
        .get_mut(&owner_vk)
        .is_some_and(|join| join.fire_not_found_retry(generation, now));
    if fired {
        if let Err(e) = tx.unbounded_send(
            crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage::ProcessRooms,
        ) {
            error!("Failed to request an invitation retry: {}", e);
        }
    }
    fired
}

/// Adopt a backward-probe-recovered state (freenet/river#292, Task 3): the
/// probe driver found real state in a legacy generation and already
/// CRDT-merged it with the device's local snapshot. Adopt the merged state
/// into the room's `RoomData` in `ROOMS` and PUT it forward onto the CURRENT
/// contract key so the room is no longer stranded.
///
/// `merged` is the driver's `Outcome::Recovered` payload: `merge_with_local`
/// applied, `prepare_forward` (identity for River) applied. It is UNSTRIPPED —
/// the upgrade pointer is stripped only inside `put_state_to_current_key`
/// (freenet/river#427), and the UNSTRIPPED value is what is adopted locally.
pub(crate) async fn adopt_recovered_probe_state(
    owner_vk: ed25519_dalek::VerifyingKey,
    merged: ChatRoomStateV1,
) {
    // Adopt the merged state into the room's RoomData. If the room is still a
    // placeholder (a fresh import), replace wholesale — exactly as the normal
    // imported-room GET path does, because the placeholder's `owner_member_id`
    // differs and `merge` would reject it.
    let rooms_state = merged.clone();
    crate::util::defer(move || {
        ROOMS.with_mut(|rooms| {
            if let Some(room_data) = rooms.map.get_mut(&owner_vk) {
                merge_recovered_into_room(room_data, rooms_state, owner_vk);
            } else {
                warn!(
                    "Backward probe recovered state for room {:?} but it is no \
                     longer in ROOMS — discarding",
                    MemberId::from(owner_vk)
                );
            }
        });
    });

    // PUT the merged state forward onto the current contract key so the room
    // is no longer stranded, and subscribe to it. `put_state_to_current_key`
    // strips the upgrade pointer on the way out (freenet/river#427).
    put_state_to_current_key(owner_vk, merged, "recovered (backward probe)").await;

    crate::util::defer(move || {
        SYNC_INFO.with_mut(|sync_info| {
            sync_info.register_new_room(owner_vk);
            sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Subscribing);
        });
        // Enable notifications — the room now has real state, exactly as the
        // normal imported-room GET path does once it has adopted network state.
        mark_initial_sync_complete(&owner_vk);
    });
    crate::components::app::mark_needs_sync(owner_vk);
}

/// Fold older-generation state recovered by a probe into `room_data`. A
/// placeholder (an imported room not yet synced) is replaced wholesale, because
/// its `owner_member_id` differs and `merge` would reject it; anything else is
/// CRDT-merged, never replaced. A failed merge leaves the room untouched.
/// Returns whether the state landed.
pub(crate) fn merge_recovered_into_room(
    room_data: &mut RoomData,
    recovered: ChatRoomStateV1,
    owner_vk: ed25519_dalek::VerifyingKey,
) -> bool {
    let params = ChatRoomParametersV1 { owner: owner_vk };
    if room_data.is_awaiting_initial_sync() {
        room_data.room_state = recovered;
    } else {
        // Merge into a copy and keep it only on success: `merge` applies field
        // by field and can fail part-way, which must not leave a half-merged
        // room behind.
        let current_state = room_data.room_state.clone();
        let mut merged = current_state.clone();
        if let Err(e) = crate::room_data::merge_converging(&mut merged, &params, &recovered) {
            error!(
                "Backward probe: failed to merge recovered state for room {:?}: {}",
                MemberId::from(owner_vk),
                e
            );
            return false;
        }
        room_data.room_state = merged;
    }
    room_data.capture_self_membership_data(&params);
    let _ = room_data.repopulate_secrets_from_state();
    // A DM purge this device signed that the recovered state's winning
    // envelope omits (published with the room's next sync).
    let _ = room_data.heal_own_purges();
    true
}

/// Seed the CURRENT contract key with the device's local snapshot as the
/// genuine last resort (freenet/river#292, Task 3): the probe driver exhausted
/// every legacy generation (or there were none) without finding real state.
///
/// This is the ONLY path on which the local snapshot is PUT onto the network.
/// `local` is the driver's `Outcome::SeedLocal`/`NoLegacy` payload (the
/// captured snapshot, `prepare_forward` applied — identity for River).
pub(crate) async fn seed_current_key_with_local(
    owner_vk: ed25519_dalek::VerifyingKey,
    local: ChatRoomStateV1,
) {
    put_state_to_current_key(owner_vk, local, "local snapshot (last resort)").await;
    crate::util::defer(move || {
        SYNC_INFO.with_mut(|sync_info| {
            sync_info.register_new_room(owner_vk);
            sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Subscribing);
        });
    });
}

/// CRDT-merge `local` into `primary`, returning the merged state. On a merge
/// failure (genuinely incompatible states) returns `primary` unchanged rather
/// than losing it. `pub(crate)` so `RiverProbeOps::merge_with_local` (the
/// backward-probe decision driver's app hook) reuses the exact same merge.
pub(crate) fn merge_room_states(
    primary: ChatRoomStateV1,
    local: &ChatRoomStateV1,
    params: &ChatRoomParametersV1,
) -> ChatRoomStateV1 {
    let mut merged = primary.clone();
    match crate::room_data::merge_converging(&mut merged, params, local) {
        Ok(()) => merged,
        Err(e) => {
            warn!(
                "Backward probe: merge of recovered + local state failed ({e}); \
                 using recovered state alone"
            );
            primary
        }
    }
}

/// PUT `state` onto the room's CURRENT contract key (the key derived
/// from the owner VK + currently-bundled WASM) with `subscribe: true`.
///
/// Used by the backward probe both to push recovered stranded state
/// forward and to seed the current key with the local snapshot when no
/// stranded state was found.
async fn put_state_to_current_key(
    owner_vk: ed25519_dalek::VerifyingKey,
    state: ChatRoomStateV1,
    label: &str,
) {
    // Strip any forward upgrade pointer before PUTting FORWARD onto the current
    // contract: the pointer is only meaningful on the OLD contract, and carrying
    // it forward poisons the current generation with a pointer to an older one —
    // which a later reader then follows backward onto stale state
    // (freenet/river#427). This never clobbers a legitimate pointer already on
    // the current key: a PUT carrying `None` emits no `OptionalUpgradeV1` delta.
    let state = crate::util::strip_upgrade_pointer(&state);

    let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
    let parameters = ChatRoomParametersV1 { owner: owner_vk };
    let params_bytes = to_cbor_vec(&parameters);
    let contract_container = ContractContainer::from(ContractWasmAPIVersion::V1(
        WrappedContract::new(Arc::new(contract_code), Parameters::from(params_bytes)),
    ));
    let wrapped_state = match crate::util::whole_state_put_bytes(&owner_vk, &state) {
        Ok(bytes) => WrappedState::new(bytes),
        Err(e) => {
            error!(
                "Backward probe: not PUTting {label} state for room {:?}: {e}",
                MemberId::from(owner_vk)
            );
            return;
        }
    };

    let put_request = ContractRequest::Put {
        contract: contract_container,
        state: wrapped_state,
        related_contracts: Default::default(),
        subscribe: true,
        blocking_subscribe: false,
    };

    if let Some(web_api) = WEB_API.write().as_mut() {
        match web_api.send(ClientRequest::ContractOp(put_request)).await {
            Ok(_) => {
                info!(
                    "Backward probe: PUT {} state to current contract for room {:?}",
                    label,
                    MemberId::from(owner_vk)
                );
                // This PUT subscribes: arm its own timeout pass.
                crate::util::defer(move || {
                    crate::components::app::sync_info::subscribe_request_sent(owner_vk);
                });
            }
            Err(e) => error!(
                "Backward probe: failed to PUT {} state for room {:?}: {}",
                label,
                MemberId::from(owner_vk),
                e
            ),
        }
    } else {
        error!(
            "Backward probe: WebAPI unavailable, cannot PUT {} state for room {:?}",
            label,
            MemberId::from(owner_vk)
        );
    }
}

/// Is the per-room identity the user already holds (`self_vk`, the
/// verifying key of `RoomData.self_sk`) already a member of this room —
/// either as the owner, or present in the member list?
///
/// This is the predicate the freenet/river#367 short-circuit in
/// `handle_get_response` uses to decide a re-accept should be a no-op
/// refresh rather than a second join. It mirrors `vk_is_room_member` in
/// `receive_invitation_modal` (the accept-time guard's predicate) so the
/// two layers agree on what "already a member" means: the structural
/// backstop must recognize exactly the rooms the entry-level guard would
/// have caught, regardless of how the GET was triggered.
///
/// Note this checks the HELD `self_vk`, never the invitation's freshly
/// generated `invitee_signing_key` (which is never a member yet) — checking
/// only the latter is the original #365 mistake.
///
/// Pure (no signal access, no WASM) so it is unit-testable without
/// constructing a full `RoomData`, whose `contract_key` needs the
/// room-contract WASM — the same split `vk_is_room_member` uses.
pub(crate) fn held_key_is_member(
    owner_vk: &ed25519_dalek::VerifyingKey,
    members: &[river_core::room_state::member::AuthorizedMember],
    self_vk: &ed25519_dalek::VerifyingKey,
) -> bool {
    self_vk == owner_vk || members.iter().any(|m| &m.member.member_vk == self_vk)
}

/// Put the join event this device synthesised for an accepted invitation into `state`'s recent
/// messages in `(time, id)` order, as the room sorts them, not at the end: a message dated after
/// it may already be held (freenet/river#1253).
fn add_synthesised_join_event(state: &mut ChatRoomStateV1, join: Option<AuthorizedMessageV1>) {
    if let Some(join) = join {
        crate::util::send_time::insert_in_order(&mut state.recent_messages.messages, join);
    }
}

/// Error returned by [`build_state_for_put`] when the invitation cannot
/// complete cleanly.
///
/// The caller MUST short-circuit on these — both the PUT itself and the
/// deferred ROOMS mutation must be skipped, otherwise the local state
/// would carry a "phantom membership" that never made it onto the
/// network (next sync from the owner would silently strip it,
/// leaving the user unable to send messages with no surfaced reason).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuildStateForPutError {
    /// Room is already at `max_members`. Direct PUT bypasses the delta
    /// path's `MembersV1::remove_excess_members` trim, so the contract's
    /// `MembersV1::verify` would reject the PUT (`members.len() >
    /// max_members`). Surfacing this explicitly lets the UI report a
    /// "room full" toast/log rather than silently pushing the invitee
    /// into local-only state.
    RoomAtCapacity {
        /// `state.configuration.configuration.max_members`
        max_members: usize,
        /// `state.members.members.len()` at the time of the PUT
        current_members: usize,
    },
}

impl std::fmt::Display for BuildStateForPutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildStateForPutError::RoomAtCapacity {
                max_members,
                current_members,
            } => write!(
                f,
                "room is at capacity ({current_members}/{max_members} members); \
                 invitation cannot complete until an existing member leaves or is removed"
            ),
        }
    }
}

/// Build the state payload to PUT after accepting an invitation.
///
/// The PUT must include the invitee's join_event message so the
/// owner-side contract sees them as an active author immediately. The
/// in-memory mutation that adds this message lives inside an
/// asynchronous `defer()` block, so the PUT path (which runs
/// synchronously, before the deferred closure ever executes) cannot
/// observe it via `ROOMS`. We mirror the same mutation here, producing
/// a state value that goes straight on the wire.
///
/// Without this, the invitee is silently pruned by the owner's
/// `post_apply_cleanup` until the next sync delta lands carrying the
/// invitee's join_event — the underlying cause of the
/// "newly-invited member silently dropped" symptom (Bug #3, issue
/// #110, Ivvor 2026-05-17).
///
/// The PUT must ALSO include the invitee's `member_info` entry — passed
/// in by the caller, who builds it once and reuses the identical value
/// for the deferred local ROOMS mutation. A member present in `members`
/// but absent from `member_info` renders as "Unknown" to every other
/// peer. PR #272 added the join_event injection but omitted member_info,
/// which is the regression this restores.
///
/// Returns the new state plus, when a join_event was synthesised, the
/// `AuthorizedMessageV1` itself. The deferred ROOMS mutation MUST
/// reuse this same message (rather than signing a fresh one with a
/// new timestamp) — otherwise the local state and the PUT state
/// would each carry a different-IDed join_event for the same
/// acceptance, leaving the room with duplicate "joined" entries after
/// the sync settles. See Codex review of PR #272.
///
/// Returns `Err(BuildStateForPutError::RoomAtCapacity)` when the room
/// is at `max_members`. The caller MUST short-circuit on this — both
/// the PUT and the deferred ROOMS mutation must be skipped, otherwise
/// the invitee ends up with a "phantom local membership" that doesn't
/// exist on the network. See HIGH-1 finding on PR #272 review round 2.
///
/// Synchronous, state-only mutation — no signal access, no I/O. The
/// `time` parameter is injected so tests can fix the join_event
/// timestamp deterministically; production calls pass
/// `get_current_system_time()`. (Earlier docs claimed "pure function";
/// that was wrong — synthesising a real-time-stamped `MessageV1` is
/// neither pure nor referentially transparent. See HIGH-2 finding on
/// PR #272 review round 2.)
pub(crate) fn build_state_for_put(
    mut state: ChatRoomStateV1,
    owner_vk: ed25519_dalek::VerifyingKey,
    invitee_sk: &ed25519_dalek::SigningKey,
    authorized_member: &river_core::room_state::member::AuthorizedMember,
    member_info: Option<&AuthorizedMemberInfo>,
    time: std::time::SystemTime,
) -> Result<(ChatRoomStateV1, Option<AuthorizedMessageV1>), BuildStateForPutError> {
    let self_vk = invitee_sk.verifying_key();

    // The owner accepts their own state as-is — no synthesised
    // join_event, no member injection.
    if self_vk == owner_vk {
        return Ok((state, None));
    }

    let already_member = state
        .members
        .members
        .iter()
        .any(|m| m.member.member_vk == self_vk);
    if already_member {
        // The invitee is already in `members`. If they are also missing
        // from `member_info` (a retry of a partially-completed accept, or
        // a legacy stranding) this PUT does not heal them — but the room
        // is now an existing room, so the GET-path `build_member_info_heal`
        // self-heal covers it on the next GET. Same delayed-heal class as
        // issue #295.
        return Ok((state, None));
    }

    // Refuse to inject the invitee if doing so would push the full-state
    // `members.len()` over `max_members`. Direct PUT bypasses the delta
    // path's `MembersV1::remove_excess_members` trim, so the contract's
    // `validate_state` (which calls `MembersV1::verify`, which rejects
    // `members.len() > max_members`) would refuse the PUT and the
    // invitation would never complete.
    //
    // Earlier (PR #272 second pass) this branch returned `Ok((state,
    // None))` and the caller still pushed the invitee into local
    // ROOMS state under the "fall back to pre-PR-B behaviour"
    // assumption — but that left the user with a local-only
    // membership the owner would never know about, silently stripped
    // on next sync. We now surface the failure explicitly so the
    // caller can short-circuit before mutating ROOMS. See HIGH-1
    // finding on PR #272 review round 2.
    let max_members = state.configuration.configuration.max_members;
    if state.members.members.len() >= max_members {
        return Err(BuildStateForPutError::RoomAtCapacity {
            max_members,
            current_members: state.members.members.len(),
        });
    }

    state.members.members.push(authorized_member.clone());

    // Inject the invitee's member_info alongside the member entry. Without
    // this, the invitee lands in the contract's `members` list with no
    // `member_info`, so every other peer renders them as "Unknown" (the
    // PR #272 regression). The caller builds `member_info` once and reuses
    // the SAME value for the deferred local ROOMS mutation, keeping the
    // PUT state and local state byte-identical. The entry is self-signed
    // by the invitee — the room contract rejects member_info signed by
    // any other key.
    //
    // `member_info` is `None` only when the room is private and its
    // secret was not yet available to seal the nickname: we publish no
    // member_info rather than leak a plaintext nickname, and the
    // self-heal (`build_member_info_heal`) restores it on a later GET.
    if let Some(member_info) = member_info {
        state.member_info.member_info.push(member_info.clone());
    }

    let join_msg = MessageV1 {
        room_owner: MemberId::from(owner_vk),
        author: MemberId::from(&self_vk),
        content: RoomMessageBody::join_event(),
        time: time.into(),
    };
    let auth_join = AuthorizedMessageV1::new(join_msg, invitee_sk);
    crate::util::send_time::insert_in_order(&mut state.recent_messages.messages, auth_join.clone());

    Ok((state, Some(auth_join)))
}

/// An invitation's join completed: close its dialog, and open the room if the
/// user asked for the join or has nothing else open (including startup before
/// a saved room has loaded from the delegate). A join River resumed by itself
/// must not replace what the user is reading (freenet/river#557); the room
/// still appears in the room list. Call from a deferred context.
fn finish_invite_join(owner_vk: ed25519_dalek::VerifyingKey) {
    // PENDING_INVITES is a GlobalSignal: writing to it re-renders the dialog.
    let finished = PENDING_INVITES.with_mut(|pending| pending.finish_join(&owner_vk));
    if finished.is_some() {
        info!(
            "Marked invitation as Subscribed for {:?}",
            MemberId::from(owner_vk)
        );
    }
    let user_asked = finished.unwrap_or(false);
    if !user_asked && crate::public_room::main_pane_in_use() {
        info!("Resumed join finished in the background; leaving the open room alone");
        return;
    }
    // Already in a deferred context: close the pane synchronously so
    // main_pane_in_use(), clearing VIEWED_ROOM/DISCOVER_OPEN, and selecting
    // CURRENT_ROOM happen in the same tick.
    crate::public_room::close_now();
    CURRENT_ROOM.with_mut(|current_room| {
        current_room.owner_key = Some(owner_vk);
    });
    if user_asked {
        *MOBILE_VIEW.write() = MobileView::Chat;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use freenet_scaffold::ComposableState;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{AuthorizedMember, Member};
    use river_core::room_state::privacy::SealedBytes;

    /// Build a public-room `AuthorizedMemberInfo` self-signed by `sk`,
    /// so the `build_state_for_put` tests can supply the member_info
    /// parameter the production caller builds before the PUT.
    fn test_member_info(sk: &SigningKey) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version: 0,
                preferred_nickname: SealedBytes::public(b"Tester".to_vec()),
                deputies: Vec::new(),
                kem_public_key: None,
            },
            sk,
        )
    }

    /// Regression test for Bug #3 PR B (issue #110, Ivvor 2026-05-17):
    /// the state PUT to the network after accepting an invitation must
    /// contain the invitee's synthesised join_event. Without it, the
    /// owner's `post_apply_cleanup` prunes the invitee from members on
    /// the very first state ingestion (no authored messages, no DMs).
    #[test]
    fn build_state_for_put_includes_synthesised_join_event() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();

        // Pre-acceptance state: owner config only, invitee not yet in
        // members. This matches what the invitee fetches via GET — the
        // owner hasn't added them yet, they're authenticating via their
        // invitation token.
        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };

        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: invitee_vk,
            },
            &owner_sk,
        );

        // Use a fixed timestamp so the test is deterministic — the
        // production code passes `get_current_system_time()`.
        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let (put_state, synthesised_join_event) = build_state_for_put(
            state,
            owner_vk,
            &invitee_sk,
            &authorized_member,
            Some(&test_member_info(&invitee_sk)),
            fixed_time,
        )
        .expect("non-capacity invitee path must succeed");

        // Member is in the state.
        assert!(
            put_state
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == invitee_vk),
            "PUT state must include the invitee as a member"
        );
        // join_event is in recent_messages (matched by content type
        // — RoomMessageBody represents events as Public messages with
        // CONTENT_TYPE_EVENT, not a dedicated variant).
        let join_present = put_state.recent_messages.messages.iter().any(|m| {
            m.message.author == MemberId::from(&invitee_vk) && m.message.content.is_event()
        });
        assert!(
            join_present,
            "PUT state must include the invitee's join_event so the owner-side \
             post_apply_cleanup doesn't prune them on first ingestion"
        );

        // The returned synthesised join_event must match the one in the
        // PUT state byte-for-byte. The defer block uses this exact
        // message to keep the local state and the PUT state in sync —
        // re-signing a fresh one with a new timestamp would leave the
        // room with duplicate "joined" entries.
        let returned = synthesised_join_event
            .as_ref()
            .expect("non-owner path must return the synthesised join_event");
        let in_state_join = put_state
            .recent_messages
            .messages
            .iter()
            .find(|m| {
                m.message.author == MemberId::from(&invitee_vk) && m.message.content.is_event()
            })
            .expect("join_event must be in state");
        assert_eq!(
            returned.id(),
            in_state_join.id(),
            "returned join_event MessageId must match the one in the PUT state"
        );

        // And critically: when we run post_apply_cleanup on this state
        // (as the owner-side contract would on receiving the PUT),
        // the invitee must SURVIVE — not be pruned for inactivity.
        let mut after_cleanup = put_state;
        let params = ChatRoomParametersV1 { owner: owner_vk };
        after_cleanup
            .post_apply_cleanup(&params)
            .expect("post_apply_cleanup must succeed on valid state");
        assert!(
            after_cleanup
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == invitee_vk),
            "invitee must survive owner-side post_apply_cleanup — that's the whole \
             point of including the join_event in the PUT"
        );
    }

    /// freenet/river#1253: the join event goes into `recent_messages` in
    /// `(time, id)` order, not at the end, so it never shows below a message
    /// dated after it before the next merge re-sorts.
    #[test]
    fn the_join_event_is_inserted_in_time_order() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();
        let join_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let later = river_core::SignedTime::from(join_time) + std::time::Duration::from_secs(60);
        let held = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: MemberId::from(&owner_vk),
                author: MemberId::from(&owner_vk),
                time: later,
                content: RoomMessageBody::public("later".into()),
            },
            &owner_sk,
        );
        let state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk),
            recent_messages: river_core::room_state::message::MessagesV1 {
                messages: vec![held.clone()],
                ..Default::default()
            },
            ..Default::default()
        };
        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: invitee_vk,
            },
            &owner_sk,
        );
        let (put_state, join) = build_state_for_put(
            state,
            owner_vk,
            &invitee_sk,
            &authorized_member,
            Some(&test_member_info(&invitee_sk)),
            join_time,
        )
        .expect("build");
        let join = join.expect("join event");
        let ids: Vec<_> = put_state
            .recent_messages
            .messages
            .iter()
            .map(|m| m.id())
            .collect();
        assert_eq!(ids, vec![join.id(), held.id()], "the join sorts first");
    }

    /// freenet/river#1253: the accept path's local copy of the join event is inserted in
    /// `(time, id)` order too, not appended after a message dated later.
    #[test]
    fn the_accept_path_inserts_the_join_event_in_order() {
        let mut rng = rand::thread_rng();
        let sk = SigningKey::generate(&mut rng);
        let vk = sk.verifying_key();
        let mk = |secs: u64, text: &str| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: MemberId::from(&vk),
                    author: MemberId::from(&vk),
                    time: river_core::SignedTime::new(secs, 0).unwrap(),
                    content: RoomMessageBody::public(text.into()),
                },
                &sk,
            )
        };
        let (early, late, join) = (mk(10, "early"), mk(30, "late"), mk(20, "join"));
        let mut state = ChatRoomStateV1::default();
        state.recent_messages.messages = vec![early.clone(), late.clone()];
        add_synthesised_join_event(&mut state, Some(join.clone()));
        let ids: Vec<_> = state
            .recent_messages
            .messages
            .iter()
            .map(|m| m.id())
            .collect();
        assert_eq!(ids, vec![early.id(), join.id(), late.id()]);
        add_synthesised_join_event(&mut state, None);
        assert_eq!(state.recent_messages.messages.len(), 3);
    }

    /// Regression test for the PR #272 "Unknown member" bug: the state
    /// PUT after accepting an invitation must also include the invitee's
    /// `member_info` entry. Without it the invitee is in `members` on the
    /// contract but absent from `member_info`, so every other peer
    /// renders them as "Unknown".
    #[test]
    fn build_state_for_put_includes_member_info() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();

        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };
        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: invitee_vk,
            },
            &owner_sk,
        );
        let member_info = test_member_info(&invitee_sk);
        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);

        let (put_state, _) = build_state_for_put(
            state,
            owner_vk,
            &invitee_sk,
            &authorized_member,
            Some(&member_info),
            fixed_time,
        )
        .expect("non-capacity invitee path must succeed");

        // The invitee's member_info must be in the PUT state.
        let invitee_id = MemberId::from(&invitee_vk);
        assert!(
            put_state
                .member_info
                .member_info
                .iter()
                .any(|i| i.member_info.member_id == invitee_id),
            "PUT state must include the invitee's member_info — without it \
             every other peer renders the invitee as \"Unknown\" (PR #272 bug)"
        );

        // It must survive the owner-side post_apply_cleanup and the
        // contract's verify() — proving it is a well-formed, self-signed
        // entry the room contract accepts.
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let mut after_cleanup = put_state;
        after_cleanup
            .post_apply_cleanup(&params)
            .expect("post_apply_cleanup must succeed");
        assert!(
            after_cleanup
                .member_info
                .member_info
                .iter()
                .any(|i| i.member_info.member_id == invitee_id),
            "invitee member_info must survive post_apply_cleanup"
        );
        after_cleanup
            .verify(&after_cleanup, &params)
            .expect("PUT state with injected member_info must verify");
    }

    /// `build_state_for_put` with `member_info: None` — the private-room
    /// path where the room secret was unavailable to seal the nickname.
    /// The member + join_event are still injected, but NO `member_info`
    /// entry is added; the self-heal restores it (properly sealed) on a
    /// later GET. A regression that re-added an unconditional
    /// `member_info` push — the PR #272 mistake — would fail this test.
    #[test]
    fn build_state_for_put_omits_member_info_when_none() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();

        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };
        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: invitee_vk,
            },
            &owner_sk,
        );
        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);

        let (put_state, join) = build_state_for_put(
            state,
            owner_vk,
            &invitee_sk,
            &authorized_member,
            None,
            fixed_time,
        )
        .expect("non-capacity invitee path must succeed");

        let invitee_id = MemberId::from(&invitee_vk);
        assert!(
            put_state
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == invitee_vk),
            "member is still injected even when member_info is None"
        );
        assert!(join.is_some(), "join_event is still synthesised");
        assert!(
            !put_state
                .member_info
                .member_info
                .iter()
                .any(|i| i.member_info.member_id == invitee_id),
            "member_info must be omitted when None is passed"
        );
    }

    /// Owner PUTting their own state must NOT have anything synthesised
    /// — they're not joining their own room.
    #[test]
    fn build_state_for_put_owner_path_is_noop() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };

        // Use a dummy authorized_member with the owner's VK — the owner
        // path returns early before reading it.
        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: owner_vk,
            },
            &owner_sk,
        );

        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let (put_state, synthesised_join_event) = build_state_for_put(
            state.clone(),
            owner_vk,
            &owner_sk,
            &authorized_member,
            Some(&test_member_info(&owner_sk)),
            fixed_time,
        )
        .expect("owner path must succeed");

        assert!(
            put_state.members.members.is_empty(),
            "owner path must not inject members"
        );
        assert!(
            put_state.recent_messages.messages.is_empty(),
            "owner path must not inject join_event"
        );
        assert!(
            synthesised_join_event.is_none(),
            "owner path must not return a synthesised join_event"
        );
    }

    /// Regression test for HIGH-1 on PR #272 review round 2:
    /// when the room is at capacity, `build_state_for_put` MUST return
    /// `Err(RoomAtCapacity)` rather than silently returning the
    /// pre-acceptance state unchanged.
    ///
    /// Before this fix the function returned `Ok((state_unchanged,
    /// None))` for capacity-exceeded rooms. The caller's deferred
    /// ROOMS mutation then pushed the invitee into local state
    /// anyway — leaving the user with a "phantom local
    /// membership" the network never saw, silently stripped on next
    /// sync, with NO user-facing signal. Returning an Err lets the
    /// caller short-circuit BEFORE touching ROOMS, so the user gets
    /// an explicit "room full" failure rather than a confusing local
    /// state that quietly evaporates.
    ///
    /// Earlier this test also covered the second-pass Codex review
    /// (PR #272 round 2) — bypassing the
    /// `MembersV1::remove_excess_members` trim and pushing past
    /// `max_members` would make the contract reject the PUT.
    #[test]
    fn build_state_for_put_errs_at_capacity() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();

        // Configure a tiny room (cap = 1) and seed it with one existing
        // member so adding the invitee would push to 2 > cap.
        let mut config = Configuration::default();
        config.max_members = 1;
        let auth_config = AuthorizedConfigurationV1::new(config, &owner_sk);

        let existing_sk = SigningKey::generate(&mut rng);
        let existing = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: existing_sk.verifying_key(),
            },
            &owner_sk,
        );
        let state = ChatRoomStateV1 {
            configuration: auth_config,
            members: river_core::room_state::member::MembersV1 {
                members: vec![existing.clone()],
            },
            ..Default::default()
        };

        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: invitee_vk,
            },
            &owner_sk,
        );

        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let result = build_state_for_put(
            state.clone(),
            owner_vk,
            &invitee_sk,
            &authorized_member,
            Some(&test_member_info(&invitee_sk)),
            fixed_time,
        );

        // Must surface the failure explicitly.
        match result {
            Err(BuildStateForPutError::RoomAtCapacity {
                max_members,
                current_members,
            }) => {
                assert_eq!(max_members, 1);
                assert_eq!(current_members, 1);
            }
            other => panic!(
                "expected RoomAtCapacity error, got {:?} — see HIGH-1 finding \
                 on PR #272 review round 2",
                other
            ),
        }
    }

    /// Companion to `build_state_for_put_errs_at_capacity` —
    /// pins HIGH-1's secondary requirement: capacity-exceeded
    /// `build_state_for_put` returns the input state UNTOUCHED via
    /// its Result::Err discard, so any pre-existing state shape is
    /// preserved if a caller inspects the input value after the
    /// Err. (Conceptual: this is the OWNER's view of the room — we
    /// must not silently mutate it just because someone tried to
    /// accept an invite past capacity.)
    #[test]
    fn build_state_for_put_input_state_unchanged_on_capacity_error() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();

        let mut config = Configuration::default();
        config.max_members = 1;
        let auth_config = AuthorizedConfigurationV1::new(config, &owner_sk);

        let existing_sk = SigningKey::generate(&mut rng);
        let existing = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: existing_sk.verifying_key(),
            },
            &owner_sk,
        );
        let state = ChatRoomStateV1 {
            configuration: auth_config,
            members: river_core::room_state::member::MembersV1 {
                members: vec![existing],
            },
            ..Default::default()
        };

        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: invitee_vk,
            },
            &owner_sk,
        );

        let snapshot = state.clone();
        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let _ = build_state_for_put(
            state,
            owner_vk,
            &invitee_sk,
            &authorized_member,
            Some(&test_member_info(&invitee_sk)),
            fixed_time,
        );

        // The snapshot is what we passed in. The function consumes
        // `state` by value, so direct equality is the assertion that
        // matters in production: the caller's clone (`retrieved_state`
        // in the caller) is never touched on Err — because the Err
        // path doesn't mutate `state` before returning.
        let params = ChatRoomParametersV1 { owner: owner_vk };
        snapshot
            .verify(&snapshot, &params)
            .expect("input state must still verify");
        assert_eq!(snapshot.members.members.len(), 1);
        assert!(
            !snapshot
                .members
                .members
                .iter()
                .any(|m| m.member.member_vk == invitee_vk),
            "invitee must not appear in the snapshot"
        );
    }

    /// HIGH-2 / determinism pin: `build_state_for_put` accepts a
    /// `time: SystemTime` parameter so the synthesised join_event's
    /// timestamp is deterministic in tests. Calling with the SAME
    /// inputs (same state, same keys, same time) must produce a
    /// byte-identical `AuthorizedMessageV1` — same MessageId, same
    /// signature. Earlier the function called
    /// `get_current_system_time()` internally and the
    /// doc-comment falsely claimed "pure function".
    #[test]
    fn build_state_for_put_is_deterministic_given_time() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let invitee_vk = invitee_sk.verifying_key();

        let config = AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk);
        let state = ChatRoomStateV1 {
            configuration: config,
            ..Default::default()
        };

        let authorized_member = AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk: invitee_vk,
            },
            &owner_sk,
        );

        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let member_info = test_member_info(&invitee_sk);
        let (_, j1) = build_state_for_put(
            state.clone(),
            owner_vk,
            &invitee_sk,
            &authorized_member,
            Some(&member_info),
            fixed_time,
        )
        .expect("must succeed");
        let (_, j2) = build_state_for_put(
            state,
            owner_vk,
            &invitee_sk,
            &authorized_member,
            Some(&member_info),
            fixed_time,
        )
        .expect("must succeed");

        let j1 = j1.expect("first synthesised join_event");
        let j2 = j2.expect("second synthesised join_event");
        assert_eq!(
            j1.id(),
            j2.id(),
            "same time -> same MessageId (deterministic)"
        );
        assert_eq!(j1.message.time, fixed_time.into());
    }

    /// freenet/river#292 Task 3/4 — the backward-probe trigger gate.
    ///
    /// `handle_get_response` fires the backward probe when a GET for the
    /// room's CURRENT contract key comes back with no real state. "No
    /// real state" is defined exactly as
    /// `configuration.verify_signature(&owner_vk).is_err()` — the same
    /// predicate as `RoomData::is_awaiting_initial_sync`.
    ///
    /// This test pins the two ends of that predicate:
    /// * a default `ChatRoomStateV1` — what an empty contract returns,
    ///   and what a freshly-imported (Task 4) or migrated room carries
    ///   before its first sync — MUST be classified as "no real state",
    ///   so the probe fires;
    /// * a genuine owner-signed configuration MUST be classified as
    ///   "real state", so the probe does NOT fire and the authoritative
    ///   current-key state is adopted instead.
    ///
    /// If this gate ever inverted, an imported room several generations
    /// behind would either never recover (probe never fires) or would
    /// clobber good current-key state with a needless probe.
    #[test]
    fn backward_probe_gate_classifies_real_vs_empty_state() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();

        // Empty / default state — an empty contract, or a fresh import
        // before sync. Its configuration is signed by the all-zero key.
        let empty = ChatRoomStateV1::default();
        assert!(
            empty.configuration.verify_signature(&owner_vk).is_err(),
            "default ChatRoomStateV1 must NOT verify against a real owner — \
             this is what makes the backward probe fire for a stranded import"
        );

        // Genuine owner-signed configuration — the probe must NOT fire.
        let real = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk),
            ..Default::default()
        };
        assert!(
            real.configuration.verify_signature(&owner_vk).is_ok(),
            "an owner-signed configuration must verify — the current key is \
             authoritative and the probe must not run"
        );
    }

    /// freenet/river#292 Task 3/4 — source-grep pin: a freshly imported
    /// room flows through `ImportIdentityModal` into `ROOMS` with default
    /// state, then through `process_rooms` (GET-first because
    /// `is_awaiting_initial_sync`) and lands in the existing-room branch
    /// of `handle_get_response`. That branch MUST route through
    /// `start_backward_probe` so an import several generations behind
    /// recovers real state instead of spinning or showing stale IDs.
    ///
    /// A future refactor that drops the `start_backward_probe` call would
    /// silently re-regress #292 for the import path; this pin fails CI if
    /// it does.
    #[test]
    fn import_recovery_routes_through_backward_probe() {
        // Search only the PRODUCTION half of the file — slice off `mod tests`
        // so this pin can't be satisfied by its own assertion-message text
        // (the failure mode the response_handler.rs pins also guard against).
        let full = include_str!("get_response.rs");
        let src = full
            .split("mod tests {")
            .next()
            .expect("get_response.rs must have production code before `mod tests`");
        assert!(
            src.contains("start_backward_probe(owner_vk,"),
            "handle_get_response must call start_backward_probe for a current-key \
             GET that returned no real state — this is the recovery entry point \
             for imported / migrated rooms stranded under an older room-contract \
             generation (freenet/river#292)."
        );
        assert!(
            src.contains("if deliver_probe_response(*key.id(), &state).await {"),
            "handle_get_response must route legacy-key GET responses into the \
             probe handler first, via deliver_probe_response (freenet/river#292)."
        );
    }

    /// freenet/river#414 round-10 P2 — source-grep pin: the post-GET migration
    /// completion callback must guard `key_migrated_to_delegate = true` +
    /// `remove_unverifiable_messages` on the captured key still matching the
    /// room's CURRENT `self_sk`, exactly like the other three migration
    /// callbacks. Without it, an identity overwrite mid-migration marks the NEW
    /// RoomData migrated (and sanitizes it) for a superseded key.
    #[test]
    fn post_get_migration_callback_guards_on_current_self_sk() {
        let full = include_str!("get_response.rs");
        let src = full
            .split("mod tests {")
            .next()
            .expect("get_response.rs must have production code before `mod tests`");
        // Anchored on the API surface rather than the exact expression text:
        // the guard now compares IDENTITIES (`self_verifying_key()`) rather than
        // raw key bytes, because `self_sk` is optional and a copy that merely
        // lacks the private key must not be mistaken for a different identity.
        assert!(
            src.contains("room_data.self_verifying_key()")
                && src.contains("migrated_key.verifying_key()"),
            "the post-GET migration completion callback must discard a stale-key \
             result (comparing room_data.self_verifying_key() against the migrated \
             key's identity) before marking migrated (freenet/river#414 round-10 P2)."
        );
    }

    /// freenet/river#365 — source-grep pin: the invitation-accept GET handler
    /// must NOT overwrite an existing per-room `self_sk` that is already a valid
    /// member. Doing so orphans the original membership — the user keeps a
    /// duplicate member entry they can never remove. The accept-time guard in
    /// `receive_invitation_modal::accept_invitation` blocks the user-facing
    /// path, but this reassignment is the structural mechanism, so it must stay
    /// gated on a membership check. A refactor that re-introduces the old
    /// unconditional owner-only overwrite would re-regress #365 for any future
    /// caller; this pin fails CI if it does.
    #[test]
    fn self_sk_overwrite_is_gated_on_existing_membership() {
        // Search only the PRODUCTION half of the file — slice off `mod tests`
        // so this pin can't be satisfied by its own assertion-message text.
        let full = include_str!("get_response.rs");
        let src = full
            .split("mod tests {")
            .next()
            .expect("get_response.rs must have production code before `mod tests`");
        assert!(
            src.contains("if !existing_is_member {"),
            "the existing-room self_sk reassignment must be gated on \
             `!existing_is_member` so it never clobbers a live membership \
             (freenet/river#365)."
        );
        assert!(
            !src.contains("if room_data.self_sk.verifying_key() != owner_vk {"),
            "the old owner-only self_sk overwrite condition must be gone — it let \
             a re-accept orphan an existing membership (freenet/river#365)."
        );
    }

    /// freenet/river#292 — `merge_room_states` CRDT-merges a recovered legacy
    /// state with the device's local snapshot before the migrating PUT. It
    /// must preserve the recovered state's owner-signed configuration (so the
    /// merged state remains valid) and must not panic when the local snapshot
    /// is an empty default.
    #[test]
    fn merge_room_states_preserves_recovered_configuration() {
        let owner_sk = SigningKey::from_bytes(&[11u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let params = ChatRoomParametersV1 { owner: owner_vk };

        // A recovered legacy state with a real owner-signed configuration.
        let recovered = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(Configuration::default(), &owner_sk),
            ..Default::default()
        };

        // Merging in an empty/default local snapshot (the fresh-import case)
        // must keep the recovered state usable — its signed configuration
        // survives the merge.
        let merged = merge_room_states(recovered, &ChatRoomStateV1::default(), &params);
        assert!(
            merged.configuration.verify_signature(&owner_vk).is_ok(),
            "merge_room_states must preserve the recovered state's owner-signed configuration"
        );
    }

    /// freenet/river#367 — the `held_key_is_member` predicate that gates the
    /// re-accept short-circuit. It must report "already a member" for:
    /// * the owner (always a member of their own room), and
    /// * a held `self_vk` that is in the member list,
    /// and must NOT report a fresh, non-member key (the case a genuine new
    /// join hits). This is the same shape as the accept-time guard's
    /// `vk_is_room_member`; if the two ever diverge, the structural backstop
    /// would stop matching the rooms the entry-level guard catches.
    #[test]
    fn held_key_is_member_matches_owner_and_members() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let owner_vk = owner_sk.verifying_key();
        let member_sk = SigningKey::generate(&mut rng);
        let member_vk = member_sk.verifying_key();
        let stranger_vk = SigningKey::generate(&mut rng).verifying_key();

        let members = vec![AuthorizedMember::new(
            Member {
                owner_member_id: owner_vk.into(),
                invited_by: owner_vk.into(),
                member_vk,
            },
            &owner_sk,
        )];

        // Owner is always a member of their own room.
        assert!(
            held_key_is_member(&owner_vk, &members, &owner_vk),
            "owner's held key must be reported as a member"
        );
        // A held key present in the member list is a member.
        assert!(
            held_key_is_member(&owner_vk, &members, &member_vk),
            "a held self_vk in the member list must be reported as a member"
        );
        // A fresh / unrelated key (the genuine-new-join case) is NOT.
        assert!(
            !held_key_is_member(&owner_vk, &members, &stranger_vk),
            "a key that is neither owner nor in the member list must NOT be reported \
             as a member — otherwise a genuine first join would be wrongly short-circuited"
        );
    }

    /// freenet/river#367 — source-grep pin: the invitation-accept GET handler
    /// MUST short-circuit to a no-op refresh, BEFORE `build_state_for_put`,
    /// when the user is already a member under their held `self_sk`. The full
    /// handler reads the `ROOMS`/`PENDING_INVITES` signals and PUTs over the
    /// WebApi, so it can't be exercised by a host unit test; this pin locks in
    /// the structural backstop instead.
    ///
    /// A refactor that removed the short-circuit — or moved it AFTER
    /// `build_state_for_put` — would re-regress #365 for any path that reaches
    /// this handler with `PENDING_INVITES` populated for an already-member
    /// room (e.g. the accept-time guard falling through on an unreadable
    /// `ROOMS`). This pin fails CI if it does.
    #[test]
    fn reaccept_get_short_circuits_before_build_state_for_put() {
        // Search only the PRODUCTION half of the file — slice off `mod tests`
        // so this pin can't be satisfied by its own assertion-message text.
        let full = include_str!("get_response.rs");
        let src = full
            .split("mod tests {")
            .next()
            .expect("get_response.rs must have production code before `mod tests`");

        let guard_idx = src.find("let already_member_under_held_key").expect(
            "handle_get_response must compute `already_member_under_held_key` from the \
                 held self_sk to short-circuit a re-accept (freenet/river#367).",
        );
        let build_idx = src
            .find("build_state_for_put(")
            .expect("handle_get_response must still call build_state_for_put on the new-join path");
        assert!(
            guard_idx < build_idx,
            "the re-accept short-circuit must be evaluated BEFORE build_state_for_put — \
             otherwise a duplicate member is PUT before the no-op refresh can intervene \
             (freenet/river#367)."
        );
        assert!(
            src.contains("held_key_is_member("),
            "the short-circuit must gate on `held_key_is_member` so it agrees with the \
             accept-time guard's membership predicate (freenet/river#367)."
        );
        // The membership decision must be made against the freshly-fetched
        // CANONICAL state (`retrieved_state`), not the local ROOMS snapshot —
        // otherwise a stale local snapshot (member pruned/banned remotely)
        // would wrongly suppress a legitimate rejoin. (Codex review of this
        // PR.) Pin that the predicate is applied to retrieved_state.members.
        assert!(
            src.contains("held_key_is_member(&owner_vk, &retrieved_state.members.members,"),
            "the re-accept short-circuit must judge membership against the canonical \
             `retrieved_state`, not the local ROOMS snapshot, so a stale local \
             membership can't suppress a legitimate rejoin (freenet/river#367)."
        );
    }

    /// What a `NotFound` for a room's current key does (freenet/river#757,
    /// #769, #292). An answered subscribe GET always ends in a seed: through
    /// the re-key merge when one is owed, directly otherwise (an unchanged
    /// hash, a first load, a new device). Anything else is left to its own
    /// timeout, except an imported placeholder, which probes the older keys.
    #[test]
    fn not_found_action_covers_every_case() {
        let prev = ContractInstanceId::new([7u8; 32]);
        let owed = || Some(vec![prev]);
        assert_eq!(
            not_found_action(true, owed(), false, false),
            NotFoundAction::MergeThenSeed(vec![prev])
        );
        assert_eq!(
            not_found_action(true, None, false, false),
            NotFoundAction::Seed
        );
        assert_eq!(
            not_found_action(false, None, true, false),
            NotFoundAction::ProbePlaceholder
        );
        assert_eq!(
            not_found_action(false, owed(), true, false),
            NotFoundAction::ProbePlaceholder
        );
        assert_eq!(
            not_found_action(false, owed(), false, false),
            NotFoundAction::Ignore
        );
        assert_eq!(
            not_found_action(false, None, false, false),
            NotFoundAction::Ignore
        );
        // A placeholder never takes the subscribe-GET route (it GETs first),
        // and owes no merge (`owed_rekey_merge` excludes it); if one ever did
        // answer a subscribe GET, it seeds like any room, as before.
        assert_eq!(
            not_found_action(true, None, true, false),
            NotFoundAction::Seed
        );
    }

    /// Fresh-profile invite stall (2026-11-25 repro run 9): the invite's GET
    /// was sent 0.7 s after Accept on a connected socket and came back
    /// `NotFound` 5.8 s later. The handler logged "no subscribe GET
    /// outstanding — ignoring", and the room never rendered. "Its own timeout"
    /// is `INVITATION_TIMEOUT_MS`, which is only evaluated inside
    /// `process_rooms`, and a fresh profile has nothing that runs it again.
    /// A `NotFound` for an invite awaiting its GET must retry the invite.
    #[test]
    fn not_found_for_pending_invite_retries_it() {
        assert_eq!(
            not_found_action(false, None, false, true),
            NotFoundAction::RetryInvite
        );
        // A placeholder probe or a subscribe-GET seed is not an invite; an
        // invite's GET is a plain GET, so neither flag is set for it.
        assert_eq!(
            not_found_action(false, None, false, false),
            NotFoundAction::Ignore
        );
        assert_eq!(
            not_found_action(true, None, false, true),
            NotFoundAction::Seed
        );
    }

    fn pending_join(room: ed25519_dalek::VerifyingKey) -> crate::invites::PendingRoomJoin {
        crate::invites::PendingRoomJoin {
            authorized_member: AuthorizedMember {
                member: Member {
                    owner_member_id: MemberId::from(room),
                    invited_by: MemberId::from(room),
                    member_vk: room,
                },
                signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
            },
            invitee_signing_key: SigningKey::from_bytes(&[43u8; 32]),
            preferred_nickname: "n".into(),
            status: PendingRoomStatus::PendingSubscription,
            subscribing_since: None,
            retry_count: 0,
            room_secrets: vec![],
            get_budget: Default::default(),
            user_initiated: true,
        }
    }

    /// freenet/river#557: which room is open after an invitation's join
    /// completes. Drives the real `finish_invite_join` against the signals.
    #[test]
    fn a_finished_join_opens_its_room_only_when_asked_or_nothing_is_open() {
        use crate::discover_view::DISCOVER_OPEN;
        use dioxus::prelude::*;
        let key = |n: u8| SigningKey::from_bytes(&[n; 32]).verifying_key();
        let (joined, reading) = (key(70), key(71));
        // Returns the open room, and whether Discover is still open.
        let run = |user_initiated: bool, open: Option<_>, discover: bool| {
            let dom = VirtualDom::new(|| rsx! {});
            dom.in_scope(ScopeId::ROOT, || {
                let mut join = pending_join(joined);
                join.status = PendingRoomStatus::Subscribing;
                join.user_initiated = user_initiated;
                PENDING_INVITES.with_mut(|p| p.map.insert(joined, join));
                CURRENT_ROOM.with_mut(|c| c.owner_key = open);
                *DISCOVER_OPEN.write() = discover;
                finish_invite_join(joined);
                assert_eq!(
                    PENDING_INVITES.read().map[&joined].status,
                    PendingRoomStatus::Subscribed,
                    "the dialog closes either way"
                );
                (CURRENT_ROOM.peek().owner_key, *DISCOVER_OPEN.peek())
            })
        };
        // The user clicked Accept: they are taken to the room.
        assert_eq!(run(true, Some(reading), false), (Some(joined), false));
        assert_eq!(run(true, None, false), (Some(joined), false));
        assert_eq!(run(true, None, true), (Some(joined), false));
        // River resumed the join: what they are reading stays open.
        assert_eq!(run(false, Some(reading), false), (Some(reading), false));
        assert_eq!(run(false, None, true), (None, true));
        // Nothing is open, so the joined room is better than a blank pane.
        assert_eq!(run(false, None, false), (Some(joined), false));
    }

    /// freenet/river#557: a background join leaves a viewed public room open,
    /// while a user-initiated join closes the viewer and opens the joined room.
    #[test]
    fn viewed_public_room_stays_open_for_background_join_and_closes_for_clicked_join() {
        use crate::public_room::{viewed_from_param, VIEWED_ROOM};
        use dioxus::prelude::*;
        let bg_joined = SigningKey::from_bytes(&[72u8; 32]).verifying_key();
        let clicked_joined = SigningKey::from_bytes(&[79u8; 32]).verifying_key();
        let viewed = SigningKey::from_bytes(&[73u8; 32]).verifying_key();
        let viewed_param = bs58::encode(viewed.as_bytes()).into_string();
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            let mut join = pending_join(bg_joined);
            join.user_initiated = false;
            PENDING_INVITES.with_mut(|p| p.map.insert(bg_joined, join));
            *VIEWED_ROOM.write() = Some(viewed_from_param(&viewed_param));
            finish_invite_join(bg_joined);
            assert!(VIEWED_ROOM.peek().is_some());
            assert_eq!(CURRENT_ROOM.peek().owner_key, None);

            PENDING_INVITES
                .with_mut(|p| p.map.insert(clicked_joined, pending_join(clicked_joined)));
            finish_invite_join(clicked_joined);
            assert!(VIEWED_ROOM.peek().is_none());
            assert_eq!(CURRENT_ROOM.peek().owner_key, Some(clicked_joined));
        });
    }

    /// A late completion with no pending join entry leaves an open room alone.
    #[test]
    fn finish_invite_join_without_pending_entry_leaves_open_room_alone() {
        use dioxus::prelude::*;
        let unknown = SigningKey::from_bytes(&[83u8; 32]).verifying_key();
        let reading = SigningKey::from_bytes(&[84u8; 32]).verifying_key();
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            CURRENT_ROOM.with_mut(|r| r.owner_key = Some(reading));
            finish_invite_join(unknown);
            assert_eq!(CURRENT_ROOM.peek().owner_key, Some(reading));
        });
    }

    /// Retry on the error dialog is a click, so the room opens when it lands.
    #[test]
    fn retry_after_an_error_counts_as_a_click() {
        let room = SigningKey::from_bytes(&[76u8; 32]).verifying_key();
        let missing = SigningKey::from_bytes(&[82u8; 32]).verifying_key();
        let mut join = pending_join(room);
        join.status = PendingRoomStatus::Error("no answer".into());
        join.user_initiated = false;
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(room, join);
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        assert!(pending.retry_from_error(&room, &tx));
        assert_eq!(pending.finish_join(&room), Some(true));
        assert_eq!(pending.finish_join(&room), Some(false));
        assert_eq!(pending.finish_join(&missing), None);
    }

    #[test]
    fn a_second_response_does_not_switch_rooms_again() {
        use dioxus::prelude::*;
        let joined = SigningKey::from_bytes(&[74u8; 32]).verifying_key();
        let reading = SigningKey::from_bytes(&[75u8; 32]).verifying_key();
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            PENDING_INVITES.with_mut(|p| p.map.insert(joined, pending_join(joined)));
            finish_invite_join(joined);
            assert_eq!(CURRENT_ROOM.peek().owner_key, Some(joined));
            CURRENT_ROOM.with_mut(|c| c.owner_key = Some(reading));
            finish_invite_join(joined);
            assert_eq!(CURRENT_ROOM.peek().owner_key, Some(reading));
        });
    }

    #[test]
    fn a_clicked_join_switches_mobile_view_to_chat() {
        use dioxus::prelude::*;
        let clicked = SigningKey::from_bytes(&[77u8; 32]).verifying_key();
        let resumed = SigningKey::from_bytes(&[78u8; 32]).verifying_key();
        let dom = VirtualDom::new(|| rsx! {});
        dom.in_scope(ScopeId::ROOT, || {
            PENDING_INVITES.with_mut(|p| p.map.insert(clicked, pending_join(clicked)));
            *MOBILE_VIEW.write() = MobileView::Rooms;
            finish_invite_join(clicked);
            assert_eq!(*MOBILE_VIEW.peek(), MobileView::Chat);

            let mut bg = pending_join(resumed);
            bg.user_initiated = false;
            PENDING_INVITES.with_mut(|p| p.map.insert(resumed, bg));
            CURRENT_ROOM.with_mut(|c| c.owner_key = None);
            *MOBILE_VIEW.write() = MobileView::Rooms;
            finish_invite_join(resumed);
            assert_eq!(
                *MOBILE_VIEW.peek(),
                MobileView::Rooms,
                "a background join must not switch the active mobile panel"
            );
        });
    }

    #[test]
    fn only_the_accept_controls_count_as_a_click() {
        let production = |src: &str| -> String {
            crate::util::source_scan::production_only(src)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect()
        };
        let app = production(include_str!("../../../app.rs"));
        assert_eq!(app.matches("accept_invitation(").count(), 1);
        assert!(app.contains("accept_invitation(invitation,nickname,false);"));
        let modal = production(include_str!(
            "../../../room_list/receive_invitation_modal.rs"
        ));
        assert_eq!(
            modal.matches("nickname.read().clone(),true);").count(),
            2,
            "Enter and the Accept button"
        );
        let get = production(include_str!("get_response.rs"));
        assert_eq!(
            get.matches("defer(move||finish_invite_join(owner_vk));")
                .count(),
            2,
            "both already-member refresh and normal join finish through finish_invite_join"
        );
        assert!(
            !get.contains("PendingRoomStatus::Subscribed"),
            "production code in get_response.rs must set Subscribed only via PendingInvites::finish_join"
        );
        let count_current_room_writes = |src: &str| {
            src.matches("CURRENT_ROOM.with_mut(").count()
                + src.matches("CURRENT_ROOM.write(").count()
                + src.matches("CURRENT_ROOM.try_write(").count()
                + src.matches("CURRENT_ROOM.set(").count()
        };
        assert_eq!(
            count_current_room_writes(&get),
            1,
            "only finish_invite_join selects a room"
        );
        let handler = production(include_str!("../response_handler.rs"));
        assert!(
            handler.contains("defer(move||apply_deferred_current_room_restore(saved_room_key));"),
            "delegate restore must apply CURRENT_ROOM through apply_deferred_current_room_restore"
        );
        assert_eq!(
            count_current_room_writes(&handler),
            1,
            "only apply_deferred_current_room_restore writes CURRENT_ROOM in response_handler.rs"
        );
    }

    type Tx = futures::channel::mpsc::UnboundedSender<
        crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage,
    >;

    /// One simulated invitation run against a fake clock. It drives the real
    /// transitions (`invite_not_found_step`, `fire_invite_retry`,
    /// and the `PendingInvites` invite-pass methods `process_rooms` itself
    /// calls: `reset_stuck`, `awaiting_get`, `begin_get`). Each GET arms its
    /// own `INVITATION_TIMEOUT_MS + 1 s` check, as `process_rooms` does. Every
    /// GET is answered `NotFound` after `latency_ms` (a deleted or
    /// never-created room), or never answered when it is `None`.
    /// Returns the time of every GET sent, per invitation.
    fn simulate_not_found_invites(
        n: u8,
        latency_ms: Option<f64>,
    ) -> (crate::invites::PendingInvites, Vec<Vec<f64>>) {
        use crate::components::app::freenet_api::constants::INVITATION_TIMEOUT_MS;
        use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage;
        #[derive(Debug)]
        enum Ev {
            ProcessRooms,
            NotFound(usize),
            RetryTimer(usize, u64),
        }
        let rooms: Vec<_> = (0..n)
            .map(|i| SigningKey::from_bytes(&[100 + i; 32]).verifying_key())
            .collect();
        let mut pending = crate::invites::PendingInvites::default();
        for r in &rooms {
            pending.map.insert(*r, pending_join(*r));
        }
        let (tx, mut rx): (Tx, _) = futures::channel::mpsc::unbounded();
        let mut queue: Vec<(f64, Ev)> = vec![(0.0, Ev::ProcessRooms)];
        let mut gets: Vec<Vec<f64>> = vec![Vec::new(); n as usize];
        let mut steps = 0;
        while !queue.is_empty() {
            steps += 1;
            assert!(steps < 10_000, "the simulation must terminate");
            queue.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            let (now, ev) = queue.remove(0);
            match ev {
                Ev::ProcessRooms => {
                    // The same three calls `process_rooms` makes, in order.
                    pending.reset_stuck(now);
                    for vk in pending.awaiting_get() {
                        let i = rooms.iter().position(|r| *r == vk).unwrap();
                        if pending.begin_get(&vk, now).is_none() {
                            continue;
                        }
                        gets[i].push(now);
                        if let Some(latency_ms) = latency_ms {
                            queue.push((now + latency_ms, Ev::NotFound(i)));
                        }
                        queue.push((
                            now + INVITATION_TIMEOUT_MS as f64 + 1000.0,
                            Ev::ProcessRooms,
                        ));
                    }
                }
                Ev::NotFound(i) => {
                    if let InviteNotFoundStep::RetryAfter {
                        delay_ms,
                        generation,
                    } = invite_not_found_step(&mut pending, rooms[i], now)
                    {
                        queue.push((now + delay_ms as f64, Ev::RetryTimer(i, generation)));
                    }
                }
                Ev::RetryTimer(i, generation) => {
                    fire_invite_retry(&mut pending, rooms[i], generation, now, &tx);
                }
            }
            while let Ok(msg) = rx.try_recv() {
                assert!(matches!(msg, SynchronizerMessage::ProcessRooms));
                queue.push((now, Ev::ProcessRooms));
            }
        }
        (pending, gets)
    }

    /// A room that is never found costs exactly `MAX_AUTO_INVITE_GETS` (7)
    /// GETs, all within 90 s of the first (0, 3.5, 10, 22.5, 43, 63.5, 84 s
    /// at 0.5 s latency), then the invitation shows an error and nothing
    /// more is sent: the simulation runs every pending timer to completion.
    #[test]
    fn a_never_found_invite_stops_after_its_get_budget() {
        use crate::components::app::freenet_api::constants::{
            INVITATION_TIMEOUT_MS, MAX_AUTO_INVITE_GETS,
        };
        let (pending, gets) = simulate_not_found_invites(1, Some(500.0));
        assert_eq!(MAX_AUTO_INVITE_GETS, 7);
        assert_eq!(gets[0].len(), 7, "GETs sent: {:?}", gets[0]);
        assert_eq!(
            gets[0],
            vec![0.0, 3500.0, 10000.0, 22500.0, 43000.0, 63500.0, 84000.0]
        );
        assert!(
            *gets[0].last().unwrap() < INVITATION_TIMEOUT_MS as f64,
            "the retries run off the NotFound backoff, not the 91 s backstop"
        );
        let join = pending.map.values().next().unwrap();
        assert_eq!(
            join.status,
            PendingRoomStatus::Error(crate::invites::INVITE_NOT_FOUND_ERROR.to_string())
        );
    }

    /// N invitations for never-found rooms cost exactly N x 7 GETs: one
    /// invitation's `ProcessRooms` sends nothing for another.
    #[test]
    fn many_never_found_invites_do_not_amplify() {
        for n in [2u8, 5, 20] {
            let (pending, gets) = simulate_not_found_invites(n, Some(500.0));
            assert_eq!(gets.iter().map(Vec::len).sum::<usize>(), 7 * n as usize);
            assert!(gets.iter().all(|g| g.len() == 7));
            assert!(pending
                .map
                .values()
                .all(|j| matches!(j.status, PendingRoomStatus::Error(_))));
        }
    }

    /// The bound holds whatever the NotFound latency: a slow NotFound runs
    /// into the 91 s stuck check and the 180 s total deadline instead.
    #[test]
    fn the_get_budget_holds_at_any_not_found_latency() {
        for latency in [0.0, 500.0, 5_000.0, 30_000.0, 89_000.0, 120_000.0] {
            let (pending, gets) = simulate_not_found_invites(1, Some(latency));
            assert!(
                (1..=7).contains(&gets[0].len()),
                "latency {latency}: {:?}",
                gets[0]
            );
            let first = gets[0][0];
            assert!(gets[0].iter().all(|t| t - first <= 180_000.0));
            assert!(matches!(
                pending.map.values().next().unwrap().status,
                PendingRoomStatus::Error(_)
            ));
        }
    }

    /// A GET that is never answered: the 91 s stuck check re-sends once, and
    /// the next check (182 s, past the 180 s deadline) shows the error. Two
    /// GETs in all, then nothing more.
    #[test]
    fn a_never_answered_invite_stops_at_its_deadline() {
        let (pending, gets) = simulate_not_found_invites(1, None);
        assert_eq!(gets[0], vec![0.0, 91_000.0]);
        assert_eq!(
            pending.map.values().next().unwrap().status,
            PendingRoomStatus::Error(crate::invites::INVITE_NO_ANSWER_ERROR.to_string())
        );
    }

    /// The error modal's Retry re-queues the invitation with a fresh budget
    /// and requests exactly one synchronizer pass.
    #[test]
    fn retry_from_error_requests_one_pass() {
        use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage;
        let room = SigningKey::from_bytes(&[12u8; 32]).verifying_key();
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(room, pending_join(room));
        for t in 0..7 {
            pending.begin_get(&room, t as f64);
        }
        pending.map.get_mut(&room).unwrap().status = PendingRoomStatus::Error("x".into());
        let (tx, mut rx): (Tx, _) = futures::channel::mpsc::unbounded();
        assert!(pending.retry_from_error(&room, &tx));
        let join = &pending.map[&room];
        assert_eq!(join.status, PendingRoomStatus::PendingSubscription);
        assert_eq!(join.get_budget.gets_sent, 0, "a fresh budget");
        assert!(matches!(
            rx.try_recv(),
            Ok(SynchronizerMessage::ProcessRooms)
        ));
        assert!(rx.try_recv().is_err(), "exactly one pass per click");
    }

    /// A second Retry click that lands before the re-render finds the
    /// invitation already retrying: it changes nothing and requests no pass.
    #[test]
    fn retry_from_error_ignores_an_invite_that_is_not_in_error() {
        let room = SigningKey::from_bytes(&[13u8; 32]).verifying_key();
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(room, pending_join(room));
        pending.begin_get(&room, 0.0);
        let before = pending.map[&room].get_budget.clone();
        let (tx, mut rx): (Tx, _) = futures::channel::mpsc::unbounded();
        for status in [
            PendingRoomStatus::Subscribing,
            PendingRoomStatus::PendingSubscription,
            PendingRoomStatus::Subscribed,
        ] {
            pending.map.get_mut(&room).unwrap().status = status.clone();
            assert!(!pending.retry_from_error(&room, &tx));
            assert_eq!(pending.map[&room].status, status);
            assert_eq!(pending.map[&room].get_budget, before, "budget untouched");
            assert!(rx.try_recv().is_err(), "no pass requested");
        }
    }

    /// Generations never repeat, even for a re-accepted invitation whose
    /// budget starts again from `Default`, so an old timer never matches.
    #[test]
    fn invite_get_generations_never_repeat() {
        let mut old = crate::invites::InviteGetBudget::default();
        let g1 = old.record_get_sent(0.0);
        let mut reaccepted = crate::invites::InviteGetBudget::default();
        let g2 = reaccepted.record_get_sent(0.0);
        assert_ne!(g1, 0);
        assert!(g2 > g1, "a re-accept draws a new generation");
    }

    /// A throttled or suspended tab can run a NotFound retry timer late. Past
    /// the 180 s deadline, or with all 7 GETs spent, the timer shows the error
    /// and requests nothing, and the next pass sends no GET.
    #[test]
    fn a_late_retry_timer_past_the_budget_shows_the_error() {
        // (start of the budget, GETs already sent, when the timer fires)
        for (gets_before, fire_at) in [(1u32, 181_000.0), (7, 50_000.0)] {
            let room = SigningKey::from_bytes(&[14u8; 32]).verifying_key();
            let mut pending = crate::invites::PendingInvites::default();
            pending.map.insert(room, pending_join(room));
            for t in 0..gets_before {
                pending.begin_get(&room, t as f64).unwrap();
            }
            let generation = pending.map[&room].get_budget.generation;
            // The timer was armed for this GET; the clock jumps before it fires.
            let (tx, mut rx): (Tx, _) = futures::channel::mpsc::unbounded();
            assert!(!fire_invite_retry(
                &mut pending,
                room,
                generation,
                fire_at,
                &tx
            ));
            assert_eq!(
                pending.map[&room].status,
                PendingRoomStatus::Error(crate::invites::INVITE_NOT_FOUND_ERROR.to_string()),
                "gets_before={gets_before}"
            );
            assert!(rx.try_recv().is_err(), "no pass requested");
            assert!(pending.awaiting_get().is_empty(), "no GET is queued");
        }
    }

    /// The send-time check: an invitation queued for a GET whose budget is
    /// already spent sends nothing and shows the error.
    #[test]
    fn begin_get_refuses_a_spent_budget() {
        for (gets_before, now) in [(1u32, 181_000.0), (7, 50_000.0)] {
            let room = SigningKey::from_bytes(&[15u8; 32]).verifying_key();
            let mut pending = crate::invites::PendingInvites::default();
            pending.map.insert(room, pending_join(room));
            for t in 0..gets_before {
                pending.begin_get(&room, t as f64).unwrap();
            }
            pending.map.get_mut(&room).unwrap().status = PendingRoomStatus::PendingSubscription;
            let sent_before = pending.map[&room].get_budget.gets_sent;
            assert_eq!(pending.begin_get(&room, now), None);
            let join = &pending.map[&room];
            assert_eq!(join.get_budget.gets_sent, sent_before, "no GET charged");
            // The latest GET was never answered, so the error says so.
            assert_eq!(
                join.status,
                PendingRoomStatus::Error(crate::invites::INVITE_NO_ANSWER_ERROR.to_string())
            );
        }
        // After a NotFound, the refusal says the room was not found.
        let room = SigningKey::from_bytes(&[16u8; 32]).verifying_key();
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(room, pending_join(room));
        for t in 0..7 {
            pending.begin_get(&room, t as f64).unwrap();
        }
        let InviteNotFoundStep::GaveUp = invite_not_found_step(&mut pending, room, 10.0) else {
            panic!("the eighth would exceed the budget");
        };
        pending.map.get_mut(&room).unwrap().status = PendingRoomStatus::PendingSubscription;
        assert_eq!(pending.begin_get(&room, 11.0), None);
        assert_eq!(
            pending.map[&room].status,
            PendingRoomStatus::Error(crate::invites::INVITE_NOT_FOUND_ERROR.to_string())
        );
    }

    /// A retry timer armed for an older GET does nothing once a newer GET
    /// is out, so two GETs for one invitation are never in flight.
    #[test]
    fn a_stale_invite_retry_timer_is_a_no_op() {
        let room = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(room, pending_join(room));
        let join = pending.map.get_mut(&room).unwrap();
        join.status = PendingRoomStatus::Subscribing;
        join.get_budget.record_get_sent(0.0);
        let InviteNotFoundStep::RetryAfter { generation, .. } =
            invite_not_found_step(&mut pending, room, 100.0)
        else {
            panic!("first NotFound retries");
        };
        // Before the timer fires, the 90 s path (or a re-accept) sends a newer GET.
        let join = pending.map.get_mut(&room).unwrap();
        join.get_budget.record_get_sent(1_000.0);
        let (tx, mut rx): (Tx, _) = futures::channel::mpsc::unbounded();
        assert!(!fire_invite_retry(
            &mut pending,
            room,
            generation,
            1_000.0,
            &tx
        ));
        assert_eq!(
            pending.map[&room].status,
            PendingRoomStatus::Subscribing,
            "the newer GET is left alone"
        );
        assert!(rx.try_recv().is_err(), "a stale timer requests nothing");
        // A timer for an invitation that already finished is a no-op too.
        let current = pending.map[&room].get_budget.generation;
        pending.map.get_mut(&room).unwrap().status = PendingRoomStatus::Subscribed;
        assert!(!fire_invite_retry(
            &mut pending,
            room,
            current,
            1_000.0,
            &tx
        ));
        assert!(rx.try_recv().is_err());
    }

    /// A live retry timer re-queues the invitation AND asks the synchronizer
    /// for exactly one `ProcessRooms`; without that message the invitation
    /// waits for the 91 s backstop.
    #[test]
    fn an_invite_retry_requests_process_rooms() {
        use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerMessage;
        let room = SigningKey::from_bytes(&[10u8; 32]).verifying_key();
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(room, pending_join(room));
        let join = pending.map.get_mut(&room).unwrap();
        join.status = PendingRoomStatus::Subscribing;
        let generation = join.get_budget.record_get_sent(0.0);
        let (tx, mut rx): (Tx, _) = futures::channel::mpsc::unbounded();
        assert!(fire_invite_retry(
            &mut pending,
            room,
            generation,
            3_000.0,
            &tx
        ));
        assert_eq!(
            pending.map[&room].status,
            PendingRoomStatus::PendingSubscription
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(SynchronizerMessage::ProcessRooms)
        ));
        assert!(rx.try_recv().is_err(), "exactly one request");
    }

    /// Out of budget, a NotFound shows the error and arms nothing; a user
    /// Retry starts a fresh budget.
    #[test]
    fn an_out_of_budget_not_found_shows_an_error_and_arms_nothing() {
        let room = SigningKey::from_bytes(&[11u8; 32]).verifying_key();
        let mut pending = crate::invites::PendingInvites::default();
        pending.map.insert(room, pending_join(room));
        let join = pending.map.get_mut(&room).unwrap();
        join.status = PendingRoomStatus::Subscribing;
        for t in 0..7 {
            join.get_budget.record_get_sent(t as f64);
        }
        assert_eq!(
            invite_not_found_step(&mut pending, room, 10.0),
            InviteNotFoundStep::GaveUp
        );
        assert!(matches!(
            pending.map[&room].status,
            PendingRoomStatus::Error(_)
        ));
        // A second NotFound for the errored invitation does nothing.
        assert_eq!(
            invite_not_found_step(&mut pending, room, 11.0),
            InviteNotFoundStep::NotWaiting
        );
        // Past the total deadline with budget left also gives up.
        let join = pending.map.get_mut(&room).unwrap();
        join.get_budget.restart();
        join.status = PendingRoomStatus::Subscribing;
        join.get_budget.record_get_sent(0.0);
        assert_eq!(
            invite_not_found_step(&mut pending, room, 179_000.0),
            InviteNotFoundStep::GaveUp,
            "a retry that would land past 180 s is not sent"
        );
    }

    /// The invite retry backs off and is bounded: soon enough to beat the
    /// 90 s backstop by a wide margin, never faster than `POST_PUT_DELAY_MS`,
    /// never slower than `REPUT_DELAY_MS`, so a room that really is absent
    /// costs at most one GET every 20 s.
    #[test]
    fn invite_not_found_retry_delay_backs_off_and_is_capped() {
        use crate::components::app::freenet_api::constants::{
            INVITATION_TIMEOUT_MS, POST_PUT_DELAY_MS, REPUT_DELAY_MS,
        };
        assert_eq!(invite_not_found_retry_delay_ms(0), POST_PUT_DELAY_MS);
        let mut prev = 0;
        for n in 0..64 {
            let d = invite_not_found_retry_delay_ms(n);
            assert!(d >= prev, "delay must not shrink (n={n})");
            assert!((POST_PUT_DELAY_MS..=REPUT_DELAY_MS).contains(&d));
            assert!(d < INVITATION_TIMEOUT_MS);
            prev = d;
        }
        assert_eq!(invite_not_found_retry_delay_ms(63), REPUT_DELAY_MS);
    }

    /// freenet/river#757 safety net, source pin: a `NotFound` for a room whose
    /// code-free subscribe GET is outstanding must re-seed it with a PUT. The
    /// state machine is unit-tested in `sync_info.rs`; this pins the wiring
    /// from the response to that PUT, which no native test can drive.
    #[test]
    fn not_found_on_a_subscribe_get_requests_the_seed_put() {
        let strip = |s: &str| -> String {
            crate::util::strip_comments(s)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect()
        };
        let full = include_str!("get_response.rs");
        let src = strip(full.split("mod tests {").next().unwrap());
        // Production fns in file order: complete_subscribe_get,
        // request_seed_put, handle_get_not_found, adopt_recovered_probe_state.
        let between = |head: &str, next: &str| -> String {
            let start = src
                .find(head)
                .unwrap_or_else(|| panic!("{head} must exist"));
            let rest = &src[start..];
            rest[..rest
                .find(next)
                .unwrap_or_else(|| panic!("{next} must follow {head}"))]
                .to_string()
        };

        let not_found = between(
            "pubasyncfnhandle_get_not_found(",
            "pub(crate)asyncfnadopt_recovered_probe_state(",
        );
        assert!(
            not_found.contains(
                "letanswers_subscribe_get=SYNC_INFO.with_mut(|sync_info|sync_info.subscribe_get_found_nothing(&owner_vk));"
            ) && not_found.contains(
                "matchnot_found_action(answers_subscribe_get,owed_merge,placeholder,invite_awaiting_get,){"
            ) && not_found.contains("NotFoundAction::Seed=>request_seed_put(owner_vk),"),
            "handle_get_not_found must request the seed PUT exactly when the \
             NotFound answers an outstanding subscribe GET"
        );
        // Fresh-profile invite stall: a NotFound for an invite waiting on its
        // GET schedules a retry instead of being ignored.
        assert!(
            not_found.contains("NotFoundAction::RetryInvite=>schedule_invite_retry(owner_vk),"),
            "handle_get_not_found must retry an invitation whose GET found nothing"
        );
        // freenet/river#769: a room that still owes a re-key merge folds the
        // older keys in before that seed, and seeds anyway if the merge already
        // ran on this load.
        assert!(
            not_found.contains(
                "NotFoundAction::MergeThenSeed(owed)=>{ifstart_rekey_merge(owner_vk,owed,snapshot,true).await==RekeyStart::AlreadyAttempted{request_seed_put(owner_vk);}}"
            ),
            "a NotFound for a room owing a re-key merge must merge, then seed"
        );

        let reseed = between("fnrequest_seed_put(", "pubasyncfnhandle_get_not_found(");
        let disconnected = reseed
            .find("RoomSyncStatus::Disconnected")
            .expect("the re-seed must hand the room back to process_rooms as Disconnected");
        let process = reseed
            .find("SynchronizerMessage::ProcessRooms")
            .expect("the re-seed must run ProcessRooms now, not wait for the timeout");
        assert!(
            disconnected < process,
            "Disconnected before ProcessRooms runs"
        );

        // The other consumers in handle_get_response: a subscribe GET that
        // reached the contract but found no real state (and nothing older to
        // recover) also re-seeds, and one with state completes the
        // subscription with the network state as the baseline.
        let get = between(
            "pubasyncfnhandle_get_response(",
            "fncomplete_subscribe_get(",
        );
        assert!(
            get.contains("ifcompletes_subscribe_get{request_seed_put(owner_vk);returnOk(());}"),
            "an empty-state subscribe GET with no legacy generation must re-seed"
        );
        assert!(
            get.contains("}elseifletSome(network_state)=subscribe_get_baseline{crate::util::defer(move||{complete_subscribe_get(owner_vk,network_state);});"),
            "a subscribe GET with state must complete via complete_subscribe_get"
        );
        let complete = between(
            "fncomplete_subscribe_get(",
            "pub(crate)fnlocal_state_ahead(",
        );
        let baseline = complete
            .find("update_last_synced_state(&owner_vk,&network_state)")
            .expect("the network state must become the sync baseline");
        let subscribed = complete
            .find("crate::components::app::sync_info::mark_room_subscribed(owner_vk);")
            .expect("the room must become Subscribed");
        let push = complete
            .find("mark_needs_sync(owner_vk)")
            .expect("local-only state must be pushed");
        assert!(baseline < subscribed && subscribed < push);

        let handler = strip(include_str!("../response_handler.rs"));
        assert!(
            handler.contains("ContractResponse::NotFound{instance_id}=>{handle_get_not_found(instance_id).await;"),
            "handle_api_response must route NotFound to handle_get_not_found"
        );
    }

    /// Every whole-state PUT in this file sends the normalized state:
    /// `validate_state` accepts only states cleanup leaves unchanged. There
    /// are exactly three PUT sites. Inside each `ContractRequest::Put { .. }`
    /// literal, `state:` is either `WrappedState::new(` of the bytes
    /// `whole_state_put_bytes` returned (`put_bytes`), or a `wrapped_state`
    /// binding that was built from `whole_state_put_bytes` in the same
    /// function.
    #[test]
    fn every_whole_state_put_sends_the_normalized_state() {
        let full = include_str!("get_response.rs");
        let src = full
            .split("mod tests {")
            .next()
            .expect("get_response.rs must have production code before `mod tests`");
        let compact: String = src.split_whitespace().collect();
        let puts: Vec<usize> = compact
            .match_indices("ContractRequest::Put{")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            puts.len(),
            3,
            "a PUT site was added or removed; pin it here"
        );
        for put in puts {
            let literal = &compact[put..];
            let literal = &literal[..literal.find("};").expect("the PUT literal closes")];
            let state = literal
                .split("state:")
                .nth(1)
                .expect("the PUT literal sets `state`");
            let state = &state[..state.find(",related_contracts").expect("`state` ends")];
            match state {
                "WrappedState::new(put_bytes.expect(\"checkedabove\"))" => {
                    let before = &compact[..put];
                    let bound = before
                        .rfind("letput_bytes=")
                        .expect("`put_bytes` is bound before the PUT");
                    assert!(
                        before[bound..]
                            .starts_with("letput_bytes=crate::util::whole_state_put_bytes("),
                        "`put_bytes` is not the normalized bytes"
                    );
                }
                "wrapped_state" => {
                    let before = &compact[..put];
                    let bound = before
                        .rfind("letwrapped_state=")
                        .expect("`wrapped_state` is bound before the PUT");
                    assert!(
                        before[bound..].starts_with(
                            "letwrapped_state=matchcrate::util::whole_state_put_bytes("
                        ),
                        "`wrapped_state` is not built from the normalized bytes"
                    );
                }
                other => panic!("a PUT sends a state that is not the normalized bytes: {other}"),
            }
        }
    }

    /// The invitation-accept PUT arms its own timeout pass and notes its
    /// subscribe request, after the `Subscribing` write that precedes it. The
    /// 90 s invite check armed at the GET fires before a slow GET's PUT has
    /// been outstanding for `REPUT_DELAY_MS`, so it cannot stand in for this.
    #[test]
    fn the_invite_put_arms_its_own_subscription_timeout_pass() {
        let full = include_str!("get_response.rs");
        let prod = full.split("#[cfg(test)]").next().unwrap();
        let start = prod
            .find("Sent PUT+subscribe for invited room")
            .expect("invite PUT branch");
        let end = start
            + prod[start..]
                .find("} else if is_existing_room")
                .expect("end of invite branch");
        let arm = &prod[start..end];
        assert!(
            arm.contains("sync_info::invite_put_sent(owner_vk, put_state)"),
            "the invite PUT success arm must arm its own pass"
        );
        let set_subscribing = prod
            .find("sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Subscribing);")
            .expect("Subscribing write");
        let noted = start
            + arm
                .find("sync_info::invite_put_sent(owner_vk, put_state)")
                .unwrap();
        assert!(set_subscribing < noted, "noted after Subscribing is set");
    }
}
