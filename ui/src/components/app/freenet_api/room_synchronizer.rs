#![allow(dead_code)]

use super::error::SynchronizerError;
use super::error_report::ErrorReport;
use crate::components::app::chat_delegate::save_rooms_to_delegate;
use crate::components::app::document_title::update_document_title;
use crate::components::app::freenet_api::backward_probe::{start_rekey_merge, RekeyStart};
use crate::components::app::freenet_api::constants::INVITATION_TIMEOUT_MS;
use crate::components::app::freenet_api::response_handler::get_response::request_seed_put;
use crate::components::app::notifications::{
    mark_initial_sync_complete, notify_new_messages, INITIAL_SYNC_COMPLETE,
};
use crate::components::app::receive_times::record_receive_times;
use crate::components::app::sync_info::{
    now_ms, subscribe_request_sent_in, RoomSyncStatus, SubscribeRoute, SYNC_INFO,
};
use crate::components::app::{PENDING_INVITES, ROOMS, WEB_API};
use crate::constants::ROOM_CONTRACT_WASM;
use crate::invites::PendingRoomStatus;
use crate::util::{owner_vk_to_contract_key, strip_upgrade_pointer, to_cbor_vec};
use dioxus::logger::tracing::{debug, error, info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_scaffold::ComposableState;
use freenet_stdlib::{
    client_api::{ClientRequest, ContractRequest},
    prelude::{
        ContractCode, ContractContainer, ContractInstanceId, ContractKey, ContractWasmAPIVersion,
        Parameters, UpdateData, WrappedContract, WrappedState,
    },
};
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfoV1};
use river_core::room_state::message::AuthorizedMessageV1;
use river_core::room_state::privacy::PrivacyMode;
use river_core::room_state::{
    ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta, ChatRoomStateV1Summary,
};
use std::collections::HashMap;
use std::sync::Arc;

/// CRDT-merge `incoming` into `local`, returning the delta that was applied
/// (`None` when the two were already in agreement).
///
/// This is `ComposableState::merge` unrolled, for one reason: the default
/// `merge` passes ONE `parent_state` to all three legs, and the three legs want
/// different things.
///
/// * `summarize` must see the SUMMARIZING peer's own state, with the
///   configuration the merge will end with
///   (`ChatRoomStateV1::merge_through_summary`, which summarizes as
///   `summarize_with_merged_configuration` does and applies every incoming
///   record, as the room's own whole-state merge does).
///   `MessagesV1::summarize` reads `max_recent_messages` from it to size its
///   retention horizon (and the DM summary its global cap); hand it anything
///   else and the horizon is wrong. With the PRE-merge configuration, an
///   incoming configuration that raises a cap withheld messages the merged
///   room keeps (freenet/river#703).
/// * `delta` deliberately reads nothing from it (the default `merge` would hand
///   the SENDER's `delta` the RECEIVER's state, so anything read there would be
///   the wrong peer's), but passing `incoming` keeps the argument honest.
/// * `apply_delta` ignores its outer `parent_state` entirely — the
///   `#[composable]` macro clones `self` per field — so the cheap default
///   sentinel stays, saving a full-state clone per network event
///   (freenet/river#246).
///
/// Unlike `ChatRoomStateV1::merge`, this keeps the retention horizons: it runs
/// on every network event, and a horizon that occasionally costs an extra
/// round is cheaper here than re-verifying older messages on each one. The
/// local copy is not what the merge laws judge; the contract's merge is.
///
/// Returning the delta lets tests assert on what was actually pulled over,
/// which is the only way to catch a regression that produces the right final
/// state via the wrong amount of traffic.
fn merge_incoming_state(
    local: &mut ChatRoomStateV1,
    params: &ChatRoomParametersV1,
    incoming: &ChatRoomStateV1,
) -> Result<Option<ChatRoomStateV1Delta>, String> {
    // The summary is read with the incoming configuration merged in, and
    // every incoming record is applied, as the room's own whole-state merge
    // does (freenet/river#703).
    local.merge_through_summary(params, incoming)
}

/// Apply a delta from the network to `local`, or leave `local` as it was.
///
/// `apply_delta` changes one field after another, so a delta refused at one of
/// them has already changed the fields before it, and cleanup has not run.
/// Hence the copy. (`apply_delta` itself copies the state once per field.) Its
/// outer parent is ignored, so a cheap default stands in for it
/// (freenet/river#246).
fn apply_incoming_delta(
    local: &mut ChatRoomStateV1,
    params: &ChatRoomParametersV1,
    delta: ChatRoomStateV1Delta,
) -> Result<(), String> {
    let mut next = local.clone();
    next.apply_delta(&ChatRoomStateV1::default(), params, &Some(delta))?;
    *local = next;
    Ok(())
}

/// What to send for `state` against `baseline`: `Ok(None)` when there is
/// nothing to send, `Err` when the full state could not be normalized (the
/// caller sends nothing and does NOT advance its baseline).
pub(crate) fn compute_update_data(
    state: &ChatRoomStateV1,
    baseline: Option<&ChatRoomStateV1>,
    params: &ChatRoomParametersV1,
) -> Result<Option<UpdateData<'static>>, String> {
    // Sanitize the upgrade pointer OUT of every generic sync write
    // (freenet/river#427 P2-2). The ONLY legitimate upgrade publish is the
    // owner's pointer on the OLD contract, sent via a dedicated path in
    // `process_rooms`. A device that absorbed the owner's courtesy pointer while
    // on an older generation keeps it locally, and without this the composite
    // delta (or the full-state fallback) would re-emit that (now backward)
    // pointer onto the current contract on every sync tick, re-poisoning it. A
    // stripped `state.upgrade == None` makes `OptionalUpgradeV1::delta` return
    // None, so no upgrade sub-delta is ever emitted here.
    let state = strip_upgrade_pointer(state);
    if let Some(baseline) = baseline {
        let summary = outbound_summary(baseline, params);
        Ok(state
            .delta(baseline, params, &summary)
            .map(|delta| UpdateData::Delta(to_cbor_vec(&delta).into())))
    } else {
        // A full state is validated before it is merged, so it must be the
        // normalized one (`whole_state_put_bytes`).
        crate::util::whole_state_put_bytes(&params.owner, &state)
            .map(|bytes| Some(UpdateData::State(bytes.into())))
    }
}

/// The state `process_rooms` sends for a room, and what it sends: `state`
/// normalized ONCE, and the update computed from that same value. The caller
/// persists the returned state to ROOMS and, after a successful send, stores
/// it as the room's baseline, so later deltas are computed against exactly
/// what was sent. `Err` when cleanup failed: send nothing, keep the baseline.
pub(crate) fn prepare_room_update(
    state: &ChatRoomStateV1,
    baseline: Option<&ChatRoomStateV1>,
    params: &ChatRoomParametersV1,
) -> Result<(ChatRoomStateV1, Option<UpdateData<'static>>), String> {
    let normalized = state
        .normalized(params)
        .map_err(|e| format!("room state cleanup failed: {e}"))?;
    let data = compute_update_data(&normalized, baseline, params)?;
    Ok((normalized, data))
}

/// The baseline summary for an OUTGOING update, with every retention horizon
/// neutralised.
///
/// # Why the horizons must not survive here
///
/// A retention horizon is a **receiver-published** quantity: it says "do not
/// offer me entries I would discard on arrival", and it is only meaningful
/// when the summary came from the peer that will apply the delta.
///
/// `compute_update_data`'s `baseline` is NOT a receiver. It is
/// `last_synced_state` — this device's own snapshot of what it last pushed.
/// Feeding its horizon to `delta` therefore filters the sender's outgoing
/// update against the SENDER's own retention window, which is meaningless at
/// best and lossy at worst:
///
/// `message.time` is the browser's wall clock (`get_current_system_time`), so
/// a device whose clock is behind by more than the room's retention window
/// composes messages whose `order_key()` sorts at or below its own baseline's
/// oldest retained key. Those get filtered OUT of the outgoing delta and are
/// never put on the wire at all. Worse, `compute_update_data` returning `None`
/// takes the `None` branch in `process_rooms`, which still calls
/// `sync_info.state_updated(..)` and advances the baseline — so the message is
/// never retried. It sits in the sender's own UI forever while no other peer
/// ever sees it.
///
/// Before the retention horizon existed, such a message went out and the
/// contract's own cap-prune decided its fate. Two things changed and both are
/// regressions: it is now dropped BEFORE the wire, losing the case where
/// canonical state is below cap and would have KEPT it; and the failure is
/// silent and purely local.
///
/// So the outbound path takes the id-set difference ONLY — exactly the
/// pre-horizon behaviour — and leaves retention to the contract, which is the
/// only party that knows the canonical state and the room's real cap. The
/// horizon still does its job on the RECEIVE path (`merge_incoming_state`),
/// which is where the summary genuinely belongs to the applying peer.
///
/// Pinned by `outbound_update_is_not_filtered_by_the_senders_own_horizon`,
/// `outbound_update_is_not_filtered_by_the_senders_own_dm_pair_horizon`, and
/// `outbound_update_is_not_filtered_by_the_senders_own_dm_global_horizon`.
fn outbound_summary(
    baseline: &ChatRoomStateV1,
    params: &ChatRoomParametersV1,
) -> ChatRoomStateV1Summary {
    // The keep-or-clear decision for each summary field, and the exhaustive
    // destructure that makes a new horizon-shaped field a compile error,
    // live in `ChatRoomStateV1Summary::without_retention_horizons` (shared
    // with the contract's whole-state merge, freenet/river#703). Note what it
    // does NOT guard: only `MessagesSummary` and `DirectMessagesSummary` are
    // destructured leaf by leaf, so when the `MembersV1` follow-up adds
    // `MembersSummary.horizon` (see "Not fixed here"), nothing will fail to
    // compile; whoever writes it must neutralise it there (freenet/river#519).
    baseline
        .summarize(baseline, params)
        .without_retention_horizons()
}

/// Send `record`, a member record the room holds, again as a members-only
/// UPDATE: a sponsorship's Retry (`newcomer_sponsor`). The ordinary sync sends
/// only what differs from the last state it sent, which already has the record.
/// Re-sending a signed record is harmless.
pub(crate) fn send_sponsor_record_update(
    owner_vk: VerifyingKey,
    record: river_core::room_state::member::AuthorizedMember,
    newcomer: MemberId,
    token: u64,
) {
    let key = owner_vk_to_contract_key(&owner_vk);
    let delta = ChatRoomStateV1Delta {
        members: Some(river_core::room_state::member::MembersDelta::new(vec![
            record,
        ])),
        ..Default::default()
    };
    let update_request = ContractRequest::Update {
        key,
        data: UpdateData::Delta(to_cbor_vec(&delta).into()),
    };
    crate::util::safe_spawn_local(async move {
        if let Some(web_api) = WEB_API.write().as_mut() {
            match web_api
                .send(ClientRequest::ContractOp(update_request))
                .await
            {
                Ok(_) => {
                    info!(
                        "Sent a sponsorship again for room {:?}",
                        MemberId::from(owner_vk)
                    );
                    crate::components::conversation::newcomer_sponsor::note_update_sent(
                        owner_vk,
                        crate::components::conversation::newcomer_sponsor::Carried::Record(
                            newcomer, token,
                        ),
                    );
                }
                Err(e) => warn!(
                    "Failed to send a sponsorship again for room {:?}: {}",
                    MemberId::from(owner_vk),
                    e
                ),
            }
        }
    });
}

/// Send a member-info self-heal as a standalone, member_info-only UPDATE.
///
/// This is the UPDATE-path counterpart to the GET-path self-heal in
/// `get_response.rs`. For a private room, a freshly-invited member's
/// invitation-accept PUT omits `member_info` when the room secret was not yet
/// available to seal the nickname (it cannot leak a plaintext nickname). The
/// secret normally arrives later via a subscription UPDATE, and once it does
/// `build_member_info_heal` can finally seal and publish the nickname — but the
/// GET-path heal never runs on the UPDATE path, so without this the member
/// stays "Unknown" to every other peer until the next full GET (app reload).
/// See freenet/river#295.
///
/// `heal_info` must already have been built (inside the `ROOMS.with_mut`
/// borrow, against the post-merge network state) and handed out here so the
/// send happens AFTER the borrow is released. The delta is self-signed and
/// idempotent: re-sending it is harmless if it raced another heal, and once
/// the entry lands the next `build_member_info_heal` returns `None`, so the
/// UPDATE stops firing.
///
/// `pub(crate)` so the identity-overwrite path (`members.rs::complete_identity_import`)
/// can trigger the heal too: an in-place identity swap does NO GET, so without
/// this the new identity would render "Unknown" until an unrelated future heal
/// (freenet/river#414, Codex round-6 P2-4).
pub(crate) fn send_member_info_heal_update(
    owner_vk: VerifyingKey,
    heal_info: AuthorizedMemberInfo,
) {
    let key = owner_vk_to_contract_key(&owner_vk);
    let heal_delta = ChatRoomStateV1Delta {
        member_info: Some(vec![heal_info]),
        ..Default::default()
    };
    let update_request = ContractRequest::Update {
        key,
        data: UpdateData::Delta(to_cbor_vec(&heal_delta).into()),
    };
    wasm_bindgen_futures::spawn_local(async move {
        if let Some(web_api) = WEB_API.write().as_mut() {
            match web_api
                .send(ClientRequest::ContractOp(update_request))
                .await
            {
                Ok(_) => info!(
                    "Sent member_info self-heal UPDATE (secret arrived via UPDATE) for room {:?}",
                    MemberId::from(owner_vk)
                ),
                Err(e) => warn!(
                    "Failed to send member_info self-heal for room {:?}: {}",
                    MemberId::from(owner_vk),
                    e
                ),
            }
        } else {
            // No socket — the heal is dropped. Harmless: it is idempotent and
            // re-evaluated on the next secret-bearing UPDATE or GET.
            warn!(
                "WebAPI not available — member_info self-heal for room {:?} skipped, \
                 will retry on the next GET",
                MemberId::from(owner_vk)
            );
        }
    });
}

/// Collapse a batch of newly-landed `(sender, timestamp)` inbound DMs to one
/// entry per sender, keeping the sender's LARGEST timestamp.
///
/// One merge can land several DMs from the same peer, and after issue
/// freenet/river#526 the archive decision is made against a timestamp rather
/// than fired unconditionally — so the batch must be reduced by `max`, not by
/// "first seen wins". A batch mixing a re-landed old DM with a genuinely new
/// one has to revive the thread; picking an arbitrary member of the batch
/// would make that outcome depend on merge order.
///
/// De-duplicating also keeps one delegate save per peer per merge, which is
/// what the pre-#526 `HashSet` pass was for.
///
/// Pinned by the `fold_newly_landed_to_max_ts_*` tests.
fn fold_newly_landed_to_max_ts(landed: Vec<(MemberId, u64)>) -> Vec<(MemberId, u64)> {
    let mut best: HashMap<MemberId, u64> = HashMap::new();
    for (sender, ts) in landed {
        let slot = best.entry(sender).or_insert(ts);
        if ts > *slot {
            *slot = ts;
        }
    }
    let mut out: Vec<(MemberId, u64)> = best.into_iter().collect();
    // `HashMap` iteration order is per-process random; sort so the resulting
    // sequence of unhide/save calls is deterministic.
    out.sort_by_key(|(sender, _)| *sender);
    out
}

/// Identifies contracts that have changed in order to send state updates to Freene
#[derive(Clone)]
pub struct RoomSynchronizer {
    contract_sync_info: HashMap<ContractInstanceId, ContractSyncInfo>,
}

impl RoomSynchronizer {
    /// Applies a delta update to a room's state.
    ///
    /// Like update_room_state, deferred via setTimeout(0) on WASM to prevent
    /// re-entrant signal borrow issues. See update_room_state docs for details.
    pub(crate) fn apply_delta(&self, owner_vk: &VerifyingKey, delta: ChatRoomStateV1Delta) {
        let owner_vk = *owner_vk;
        crate::util::defer(move || {
            Self::apply_delta_inner(owner_vk, delta);
        });
    }

    /// Inner implementation of apply_delta, runs in a clean execution context on WASM.
    fn apply_delta_inner(owner_vk: VerifyingKey, delta: ChatRoomStateV1Delta) {
        // Extract new messages for notifications before entering the mutable borrow
        let new_messages = delta.recent_messages.clone();
        // Will be populated INSIDE with_mut after the merge lands so it
        // contains only DMs that actually crossed the dedupe gate
        // (`AuthorizedDirectMessage` sender_signature comparison in
        // `direct_messages::apply_delta`). Issue freenet/river#267:
        // when the user hides a thread and a new inbound DM lands in
        // the same unix-second (or with clock skew putting its
        // timestamp at `hidden_at_ts`), the filter's strict-`<=` rule
        // keeps the thread hidden. Explicit unhide is deterministic
        // and idempotent — it pairs with the existing outbound-send
        // unhide in `dm_thread_modal::do_send` so both directions
        // revive symmetrically.
        //
        // Computing this AFTER the merge (not from raw `delta.direct_messages`)
        // is load-bearing: the raw delta can carry re-deliveries of
        // already-known DMs from a peer state-summary mismatch, and
        // `apply_delta` silently drops those. If we'd fired unhide on
        // every raw entry we'd un-archive a thread the user just hid
        // every time the network re-synced an already-seen DM. By
        // diffing the post-merge `direct_messages.messages` list
        // against a pre-merge signature snapshot, we only unhide for
        // DMs that genuinely just landed.
        let mut newly_landed_inbound_senders: Vec<(MemberId, u64)> = Vec::new();

        // Will be populated inside with_mut if new messages need notification
        let mut pending_notification: Option<(
            Vec<_>,
            MemberId,
            MemberInfoV1,
            HashMap<u32, [u8; 32]>,
        )> = None;
        // freenet/river#295: populated inside with_mut when a newly-arrived
        // private-room secret lets us finally seal & publish our own
        // member_info. Sent as a standalone UPDATE AFTER the borrow releases.
        let mut pending_member_info_heal: Option<AuthorizedMemberInfo> = None;
        // Set inside with_mut when a DM purge this device signed was missing
        // from the room's winning envelope and was re-signed into local state
        // (`RoomData::heal_own_purges`); the room is marked for sync after.
        let mut purges_healed = false;

        ROOMS.with_mut(|rooms| {
            if let Some(room_data) = rooms.map.get_mut(&owner_vk) {
                let params = ChatRoomParametersV1 { owner: owner_vk };

                // Log the delta being applied, especially any member_info with versions
                if let Some(member_info) = &delta.member_info {
                    debug!("Applying member_info delta with {} items", member_info.len());
                    for info in member_info {
                        debug!("Delta contains member_info with version: {} for member: {:?}, nickname: {}",
                              info.member_info.version,
                              info.member_info.member_id,
                              info.member_info.preferred_nickname);
                    }
                }

                // Log current versions before applying delta
                debug!("Current member_info state before delta ({} items):",
                      room_data.room_state.member_info.member_info.len());
                for info in &room_data.room_state.member_info.member_info {
                    debug!("Current member_info version: {} for member: {:?}, nickname: {}",
                          info.member_info.version,
                          info.member_info.member_id,
                          info.member_info.preferred_nickname);
                }

                // Capture data for notifications before we modify room_data.
                // self_member_id is independent of room_state so it's fine to
                // snapshot pre-merge. room_secrets is captured AFTER the merge
                // + repopulate below — see #251 / Codex P3: a delta carrying a
                // back-filled secret AND new private messages would otherwise
                // leave the notification path using the pre-merge (empty) map
                // and rendering encrypted placeholders in the preview.
                // `None` when this copy carries no local identity. The delta
                // still applies in full — only the two self-relative
                // side-effects below (inbound-DM unhide, and the new-message
                // notification, which needs to know which messages are ours)
                // are skipped, because neither can be decided without knowing
                // who "self" is.
                let self_member_id: Option<MemberId> = room_data.self_member_id();

                // Issue freenet/river#267: snapshot pre-merge DM
                // signatures so we can compute "what actually landed"
                // post-merge. The raw `delta.direct_messages` may
                // include re-deliveries that the contract dedupe
                // silently drops — we must NOT unhide for those.
                let pre_merge_dm_sigs: std::collections::HashSet<[u8; 64]> = room_data
                    .room_state
                    .direct_messages
                    .messages
                    .iter()
                    .map(|m| m.sender_signature.to_bytes())
                    .collect();

                match apply_incoming_delta(&mut room_data.room_state, &params, delta) {
                    Ok(_) => {
                        // For private rooms, rebuild actions_state with decrypted content
                        // (apply_delta only processes public actions)
                        let is_private = room_data.room_state.configuration.configuration.privacy_mode
                            == PrivacyMode::Private;
                        if is_private {
                            // #251: bring `room_data.secrets` up to date with any
                            // encrypted blobs that the delta carried in for us
                            // (e.g. the delegate's PR #245 back-fill on join, or
                            // a rotation). Must run BEFORE the action_state
                            // rebuild below, which reads `get_secret_for_version`.
                            let new_secrets = room_data.repopulate_secrets_from_state();
                            if new_secrets > 0 {
                                debug!(
                                    "apply_delta: decrypted {} new room secret(s) for {:?}",
                                    new_secrets,
                                    MemberId::from(owner_vk)
                                );
                                // freenet/river#295: the secret that just
                                // arrived may be the one we were missing to
                                // seal our own nickname. If we're still
                                // stranded ("Unknown" — in `members` but
                                // absent from `member_info`), build the
                                // self-heal now against the post-merge state.
                                // Idempotent: returns `None` once the entry
                                // lands, so it only fires while genuinely
                                // stranded.
                                pending_member_info_heal =
                                    room_data.build_member_info_heal(&room_data.room_state);
                            }

                            // Re-derive actions_state with decrypted payloads
                            // (apply_delta only processes public actions). See #310.
                            room_data.rebuild_private_actions_state();
                        }

                        // The owner's own record must carry its post-quantum
                        // key, public room or private: new secret versions
                        // wait for it (`pq_secrets::owner_holds_key`) and DMs
                        // to the owner are sealed to it. The GET-path heal
                        // runs only on load, so a lost owner key UPDATE is
                        // sent again here. `None` once the record carries it.
                        if pending_member_info_heal.is_none() && room_data.is_owned_here() {
                            pending_member_info_heal =
                                room_data.build_member_info_heal(&room_data.room_state);
                        }

                        // Log versions after applying delta
                        debug!("Updated member_info state after delta ({} items):",
                              room_data.room_state.member_info.member_info.len());
                        for info in &room_data.room_state.member_info.member_info {
                            debug!("Updated member_info version: {} for member: {:?}, nickname: {}",
                                  info.member_info.version,
                                  info.member_info.member_id,
                                  info.member_info.preferred_nickname);
                        }

                        // Keep cached self membership data up to date
                        room_data.capture_self_membership_data(&params);

                        purges_healed = room_data.heal_own_purges();

                        // Issue freenet/river#267: compute newly-landed
                        // INBOUND DM senders by diffing the post-merge
                        // signature set against the pre-merge snapshot.
                        // Filtering to recipient == self_member_id
                        // ensures we don't unhide for outbound DMs (which
                        // already get their own unhide in the send path)
                        // or for DMs between two other members (which
                        // wouldn't be in a hidden thread of ours anyway).
                        for msg in &room_data.room_state.direct_messages.messages {
                            let sig_bytes = msg.sender_signature.to_bytes();
                            if pre_merge_dm_sigs.contains(&sig_bytes) {
                                continue;
                            }
                            if Some(msg.message.recipient) != self_member_id {
                                continue;
                            }
                            if Some(msg.message.sender) == self_member_id {
                                // Self-DM is dropped by the contract,
                                // but defence-in-depth.
                                continue;
                            }
                            newly_landed_inbound_senders
                                .push((msg.message.sender, msg.message.timestamp));
                        }

                        // NOTE: We do not update last_synced_state in the delta path.
                        // We only have a delta (not the full contract state), so we can't
                        // set the baseline to the contract's actual state. The full-state path
                        // (update_room_state_inner) handles baseline updates correctly.
                        // This may cause one redundant UPDATE on the next sync cycle, but
                        // it's harmless since the contract will see it as a no-op merge.

                        // Store notification data for AFTER with_mut completes
                        // (notify_new_messages calls ROOMS.read() internally, causing deadlock if called here)
                        if let Some(messages) = new_messages {
                            // Record receive timestamps for propagation delay tracking
                            let msg_ids: Vec<_> = messages.iter().map(|m| m.id()).collect();
                            record_receive_times(&msg_ids);

                            let updated_member_info = room_data.room_state.member_info.clone();
                            // Capture secrets AFTER repopulate so the
                            // notification preview can decrypt private messages
                            // encrypted at a version that was back-filled in
                            // this same delta. See #251 / Codex P3.
                            let room_secrets = room_data.secrets.clone();
                            if let Some(self_member_id) = self_member_id {
                                pending_notification = Some((messages, self_member_id, updated_member_info, room_secrets));
                            }
                        }

                        // Persist to delegate so state survives refresh.
                        // `safe_spawn_local`: spawned from inside a signal
                        // write (dioxus-signal-safety), and a no-op natively.
                        crate::util::safe_spawn_local(async {
                            if let Err(e) = save_rooms_to_delegate().await {
                                error!("Failed to save rooms to delegate after delta: {}", e);
                            }
                        });
                    }
                    Err(e) => {
                        error!("Failed to apply delta: {}", e);
                    }
                }
            } else {
                warn!("Room not found in rooms map for apply_delta, ignoring delta");
            }
        });

        // Issue freenet/river#267: revive any hidden thread for an
        // (owner_vk, sender) pair that just received an inbound DM.
        // `newly_landed_inbound_senders` was populated INSIDE with_mut
        // after the merge gate, so it contains only DMs that actually
        // crossed the dedupe (raw `delta.direct_messages.new_messages`
        // can carry re-deliveries the contract silently drops — see
        // the pre-merge-signature-snapshot comment above for why we
        // can't trust the raw delta here). Outbound DMs go through
        // their own `unhide_dm_thread` call site in
        // `dm_thread_modal::do_send` / `direct_messages::send_structured_dm`,
        // so we don't need a self-id filter on this path.
        //
        // Issue freenet/river#526: crossing the dedupe means "was not in
        // LOCAL state a moment ago", which is NOT the same as "is new
        // content". `post_apply_cleanup`'s membership sweep removes DMs
        // whose counterparty is momentarily absent from `members`, peers
        // re-offer them, and they re-land — indistinguishable here from a
        // genuinely new message. So the timestamp goes with the sender and
        // the decision is made against the pair's archive cutoff by
        // `unhide_dm_thread_if_dm_is_newer`, never unconditionally.
        for (sender, dm_ts) in fold_newly_landed_to_max_ts(newly_landed_inbound_senders) {
            crate::components::app::chat_delegate::unhide_dm_thread_if_dm_is_newer(
                owner_vk, sender, dm_ts,
            );
        }

        // freenet/river#295: a private-room secret arrived in this delta and
        // let us seal our own member_info — publish it so we stop rendering as
        // "Unknown". Sent here, after the with_mut borrow released.
        if let Some(heal_info) = pending_member_info_heal {
            send_member_info_heal_update(owner_vk, heal_info);
        }
        if purges_healed {
            crate::components::app::mark_needs_sync(owner_vk);
        }

        // Update document title after ROOMS.with_mut completes (update_document_title calls ROOMS.read())
        update_document_title();

        // Now safe to call notify_new_messages (it calls ROOMS.read() internally)
        if let Some((messages, self_member_id, member_info, room_secrets)) = pending_notification {
            notify_new_messages(
                &owner_vk,
                &messages,
                self_member_id,
                &member_info,
                &room_secrets,
            );
        }
    }
}

/// The request that seeds a room's contract on the network: the room-contract
/// WASM, its parameters and the full local state, with `subscribe: true`.
///
/// This is the re-seed that recovers a room whose state the network has lost
/// (a77bfe76), and how a room created on this device first reaches the network.
/// It is expensive (the WASM alone is ~800 KB), so a room the network should
/// already hold subscribes with [`subscribe_get_request`] instead and only
/// falls back to this when that finds nothing (freenet/river#757).
pub(crate) fn seed_put_request(
    owner_vk: &VerifyingKey,
    state: &ChatRoomStateV1,
) -> Result<ContractRequest<'static>, String> {
    let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
    let parameters = ChatRoomParametersV1 { owner: *owner_vk };
    let parameters = Parameters::from(to_cbor_vec(&parameters));
    let contract_container = ContractContainer::from(ContractWasmAPIVersion::V1(
        WrappedContract::new(Arc::new(contract_code), parameters),
    ));
    // Strip any absorbed upgrade pointer before this FORWARD seed PUT onto the
    // current contract, so an imported room that carried a backward pointer
    // does not poison the current generation (freenet/river#427 P2-2).
    // Normalized: `validate_state` accepts only states cleanup leaves
    // unchanged, and a local snapshot need not be one.
    let wrapped_state = WrappedState::new(crate::util::whole_state_put_bytes(
        owner_vk,
        &strip_upgrade_pointer(state),
    )?);
    Ok(ContractRequest::Put {
        contract: contract_container,
        state: wrapped_state,
        related_contracts: Default::default(),
        subscribe: true,
        blocking_subscribe: false,
    })
}

/// The older key a room `merge_from_source` reported as re-keyed must merge
/// in before its seed PUT (freenet/river#769), if any.
///
/// The room's own marker decides, not the reported old key: a stale copy from
/// a legacy delegate also lands in `migrated_rooms` while the copy in `ROOMS`
/// was migrated long ago, and a merge still owed from an earlier re-key names
/// an older key than the one just replaced. A placeholder (an imported room
/// not yet synced) has nothing of its own to seed; it takes the GET path,
/// whose empty or missing answer probes the older generations itself.
pub(crate) fn owed_rekey_merge(
    room: &crate::room_data::RoomData,
) -> Option<Vec<freenet_stdlib::prelude::ContractInstanceId>> {
    if room.is_awaiting_initial_sync() || room.rekey_merge.owed.is_empty() {
        return None;
    }
    Some(room.rekey_merge.owed.iter().map(|k| *k.id()).collect())
}

/// The merge a room `merge_from_source` just reported as re-keyed off
/// `old_contract_key` must run before its seed PUT (freenet/river#769): its
/// owed keys, if the re-key is fresh, i.e. the room owes a merge from the very
/// key just replaced. A stale copy from a legacy delegate also lands in
/// `migrated_rooms` for a room whose copy in `ROOMS` moved on long ago.
pub(crate) fn fresh_rekey_merge(
    room: &crate::room_data::RoomData,
    old_contract_key: &freenet_stdlib::prelude::ContractKey,
) -> Option<Vec<freenet_stdlib::prelude::ContractInstanceId>> {
    owed_rekey_merge(room).filter(|_| room.rekey_merge.owed.contains(old_contract_key))
}

/// Run `ProcessRooms` once `INVITATION_TIMEOUT_MS` has passed since an
/// invitation's GET went out, so the stuck-invite reset in `process_rooms`
/// actually gets evaluated. That reset is only checked when something runs
/// `process_rooms`, and on a fresh profile with one pending invite nothing
/// else does: a GET that never answers left the invite `Subscribing` for the
/// rest of the session. One check per GET sent, so it is bounded.
fn schedule_invite_timeout_check() {
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(std::time::Duration::from_millis(
            INVITATION_TIMEOUT_MS + 1000,
        ))
        .await;
        crate::util::defer(|| {
            let tx = crate::components::app::SYNCHRONIZER
                .read()
                .get_message_sender();
            if let Err(e) =
                tx.unbounded_send(super::freenet_synchronizer::SynchronizerMessage::ProcessRooms)
            {
                error!("Failed to schedule invitation timeout check: {}", e);
            }
        });
    });
}

/// The code-free subscribe for a room the network should already hold
/// (freenet/river#757).
///
/// `return_contract_code: false` keeps the WASM off the client socket; the node
/// still fetches and caches the code itself when it does not have it, which a
/// later `Update` needs. `subscribe: true` registers this client's subscription
/// on the node and the node's own upstream one. The reply is a `GetResponse`
/// (completed in `handle_get_response`) or, when no peer has the contract, a
/// `NotFound` (which re-seeds with [`seed_put_request`]).
pub(crate) fn subscribe_get_request(owner_vk: &VerifyingKey) -> ContractRequest<'static> {
    ContractRequest::Get {
        key: *owner_vk_to_contract_key(owner_vk).id(),
        return_contract_code: false,
        subscribe: true,
        blocking_subscribe: false,
    }
}

impl RoomSynchronizer {
    pub fn new() -> Self {
        Self {
            contract_sync_info: HashMap::new(),
        }
    }

    /// Send updates to the network for any room that has changed locally
    /// Should be called after modification detected to Signal<Rooms>
    pub async fn process_rooms(&mut self) -> Result<(), SynchronizerError> {
        info!("Processing rooms");

        // Check if WebAPI is available before processing invitations
        // This prevents updating status when we can't actually send requests
        let web_api_available = WEB_API.read().is_some();

        // Reset stuck invitations that have been in Subscribing state too long
        if web_api_available {
            let stuck = PENDING_INVITES.with_mut(|pending| pending.reset_stuck(now_ms()));
            for (vk, requeued) in stuck {
                if requeued {
                    warn!(
                        "Invitation for {:?} stuck in Subscribing, resetting for retry",
                        MemberId::from(vk)
                    );
                    SYNC_INFO
                        .write()
                        .update_sync_status(&vk, RoomSyncStatus::Disconnected);
                } else {
                    warn!(
                        "Invitation for {:?} out of retries, showing an error",
                        MemberId::from(vk)
                    );
                }
            }
        }

        // First, check for pending invitations that need subscription
        // Collect keys that need subscription without holding the read lock
        let invites_to_subscribe: Vec<VerifyingKey> = if web_api_available {
            PENDING_INVITES.read().awaiting_get()
        } else {
            // WebAPI not available, skip invitation processing until connection established
            Vec::new()
        };

        if !invites_to_subscribe.is_empty() {
            info!(
                "Found {} pending invitations to subscribe to",
                invites_to_subscribe.len()
            );

            for owner_vk in invites_to_subscribe {
                info!(
                    "Subscribing to room for invitation: {:?}",
                    MemberId::from(owner_vk)
                );

                let contract_key = owner_vk_to_contract_key(&owner_vk);

                // Register the room in SYNC_INFO and update pending invite status atomically
                // This ensures the contract ID is associated with the owner_vk
                // when the response comes back, and prevents re-processing on retry
                info!(
                    "Registering room in SYNC_INFO for owner: {:?}, contract ID: {}",
                    MemberId::from(owner_vk),
                    contract_key.id()
                );

                // Update pending invite status to prevent re-processing on concurrent calls
                // and read the retry count. A refused invitation (budget spent) sends
                // nothing and is not marked Subscribing in SYNC_INFO.
                let Some(retry_count) =
                    PENDING_INVITES.with_mut(|pending| pending.begin_get(&owner_vk, now_ms()))
                else {
                    warn!(
                        "Invitation for {:?} out of retries, showing an error",
                        MemberId::from(owner_vk)
                    );
                    continue;
                };

                // Use with_mut to scope the borrow properly and avoid AlreadyBorrowed errors
                SYNC_INFO.with_mut(|sync_info| {
                    sync_info.register_new_room(owner_vk);
                    sync_info.update_sync_status(&owner_vk, RoomSyncStatus::Subscribing);
                });

                // Always request contract code so the node caches the WASM locally.
                // Without cached WASM, subsequent Subscribe requests will be rejected
                // by the node (freenet-core#3601).
                let request_code = true;
                if retry_count >= 1 {
                    warn!("Retry #{} for {:?}", retry_count, MemberId::from(owner_vk));
                }

                let get_request = ContractRequest::Get {
                    key: *contract_key.id(),
                    return_contract_code: request_code,
                    subscribe: false,
                    blocking_subscribe: false,
                };

                let client_request = ClientRequest::ContractOp(get_request);

                // WebAPI availability was checked at the start of this function
                if let Some(web_api) = WEB_API.write().as_mut() {
                    match web_api.send(client_request).await {
                        Ok(_) => {
                            info!("Sent GetRequest for room {:?}", MemberId::from(owner_vk));
                            schedule_invite_timeout_check();
                        }
                        Err(e) => {
                            error!(
                                "Error sending GetRequest to room {:?}: {}",
                                MemberId::from(owner_vk),
                                e
                            );
                            // Update pending invite status to error
                            PENDING_INVITES.with_mut(|pending| {
                                if let Some(join) = pending.map.get_mut(&owner_vk) {
                                    join.status = PendingRoomStatus::Error(e.to_string());
                                }
                            });
                        }
                    }
                } else {
                    // This shouldn't happen since we checked at the start, but handle gracefully
                    warn!("WebAPI became unavailable during processing, resetting status");
                    PENDING_INVITES.with_mut(|pending| {
                        if let Some(join) = pending.map.get_mut(&owner_vk) {
                            join.status = PendingRoomStatus::PendingSubscription;
                        }
                    });
                }
            }
        }

        // Handle migrated rooms (freenet/river#292, Task 2; freenet/river#769).
        //
        // The bundled room-contract WASM changed since this device last saved
        // the room, so its key moved and the new key is empty on the network
        // until someone seeds it. Seeding it with the local snapshot alone
        // loses every message that reached the OLD key after this device last
        // saved, so the room is held out of the subscribe sweep below while
        // `start_rekey_merge` reads the older key(s), merges them into ROOMS,
        // and then seeds the new key with the merged state, once. A PUT onto a
        // key another member already seeded merges, so it never clobbers.
        //
        // This runs BEFORE the subscribe sweep: a re-keyed room must not go
        // out as a code-free GET (whose NotFound would seed the snapshot alone).
        //
        // The owner still sends the `OptionalUpgradeV1` pointer on the
        // OLD contract so old clients can find the new key.
        if web_api_available {
            let migrated_rooms: Vec<(VerifyingKey, freenet_stdlib::prelude::ContractKey)> =
                ROOMS.with_mut(|rooms| std::mem::take(&mut rooms.migrated_rooms));

            for (owner_vk, old_contract_key) in &migrated_rooms {
                let (new_contract_key, is_owner, owed_merge, room_state) = {
                    let rooms = ROOMS.read();
                    if let Some(room_data) = rooms.map.get(owner_vk) {
                        let is_owner = room_data.self_verifying_key() == Some(*owner_vk);
                        (
                            room_data.contract_key,
                            is_owner,
                            fresh_rekey_merge(room_data, old_contract_key),
                            room_data.room_state.clone(),
                        )
                    } else {
                        continue;
                    }
                };

                info!(
                    "Migrating room {:?} from old contract {} to new contract {}",
                    MemberId::from(*owner_vk),
                    old_contract_key.id(),
                    new_contract_key.id()
                );

                // Register the new contract id so responses resolve back to
                // this owner, with the same baseline the subscribe sweep's own
                // registration would have recorded.
                let already_syncing = SYNC_INFO.with_mut(|sync_info| {
                    let status = sync_info.get_sync_status(owner_vk).cloned();
                    if status.is_none() {
                        sync_info.register_new_room(*owner_vk);
                        sync_info.update_last_synced_state(owner_vk, &room_state);
                    }
                    matches!(
                        status,
                        Some(RoomSyncStatus::Subscribing | RoomSyncStatus::Subscribed)
                    )
                });
                // No merge owed, or a placeholder: the room needs nothing
                // special. The subscribe sweep below picks it up like any other
                // room, and its subscribe GET's empty or missing answer runs the
                // #292 probe of the older generations.
                if let Some(owed) = owed_merge.clone().filter(|_| already_syncing) {
                    // A room already subscribing or subscribed this session (a
                    // second copy reporting the re-key late) is not pulled
                    // back, and the sweep below skips it, so its merge runs in
                    // the background from here.
                    start_rekey_merge(*owner_vk, owed, room_state.clone(), false).await;
                } else if let Some(owed) = owed_merge {
                    // `Subscribing` keeps the sweep away while the walk holds
                    // the seed: each probe hop refreshes it, for at most
                    // `REKEY_SEED_WAIT`, after which (or once the walk ends)
                    // the seed PUT takes it from there.
                    SYNC_INFO.with_mut(|sync_info| {
                        sync_info.update_sync_status(owner_vk, RoomSyncStatus::Subscribing);
                    });
                    if start_rekey_merge(*owner_vk, owed, room_state, true).await
                        == RekeyStart::AlreadyAttempted
                    {
                        // Already merged on this load (a second copy of the
                        // room reported the re-key again): seed what we hold.
                        SYNC_INFO.with_mut(|sync_info| sync_info.require_seed_put(owner_vk));
                        request_seed_put(*owner_vk);
                    }
                }

                // Owner only: send upgrade pointer to old contract for old-client compat.
                // `is_owner` guarantees the local identity IS the owner, so the
                // `AuthorizedUpgradeV1` signature validates against the old contract's
                // `parameters.owner`. It does NOT guarantee the private key is held —
                // `is_owner` is decided from the public half — so the signing step
                // below still has to check (and skips the pointer if it can't sign;
                // the pointer is a courtesy for stragglers, not correctness-critical).
                if is_owner {
                    use river_core::room_state::upgrade::{AuthorizedUpgradeV1, UpgradeV1};

                    let upgrade_delta = {
                        let rooms = ROOMS.read();
                        if let Some(room_data) = rooms.map.get(owner_vk) {
                            let new_contract_id = room_data.contract_key.id();
                            let mut id_bytes = [0u8; 32];
                            id_bytes.copy_from_slice(new_contract_id.as_bytes());
                            let new_address = blake3::Hash::from(id_bytes);
                            let upgrade = UpgradeV1 {
                                owner_member_id: room_data.owner_id(),
                                version: 1,
                                new_chatroom_address: new_address,
                            };
                            let Some(self_sk) = room_data.signing_key() else {
                                warn!(
                                    "Skipping upgrade pointer for room {:?}: no local \
                                     signing key to sign it with",
                                    MemberId::from(*owner_vk)
                                );
                                continue;
                            };
                            let authorized_upgrade = AuthorizedUpgradeV1::new(upgrade, self_sk);

                            // Send a minimal delta carrying ONLY the upgrade
                            // pointer — not a full `UpdateData::State`. A full
                            // state UPDATE is run through the old contract's
                            // `validate_state` -> `ChatRoomStateV1::verify`; the
                            // previous `..Default::default()` state failed that
                            // with "Invalid signature" because its default
                            // `configuration` is unsigned (issue #127). A delta
                            // is applied via `apply_delta`, which validates only
                            // the upgrade signature against the contract's owner
                            // parameter — so the payload is just the signed
                            // upgrade pointer (~100 bytes), no unsigned default
                            // `configuration` is ever substituted, and
                            // full-state verification is never tripped.
                            ChatRoomStateV1Delta {
                                upgrade: Some(authorized_upgrade),
                                ..Default::default()
                            }
                        } else {
                            continue;
                        }
                    };

                    let update_request = ContractRequest::Update {
                        key: *old_contract_key,
                        data: UpdateData::Delta(to_cbor_vec(&upgrade_delta).into()),
                    };

                    if let Some(web_api) = WEB_API.write().as_mut() {
                        match web_api
                            .send(ClientRequest::ContractOp(update_request))
                            .await
                        {
                            Ok(_) => {
                                info!(
                                    "Sent upgrade pointer for room {:?} to old contract {}",
                                    MemberId::from(*owner_vk),
                                    old_contract_key.id()
                                );
                            }
                            Err(e) => {
                                warn!(
                                    "Failed to send upgrade pointer for room {:?}: {}",
                                    MemberId::from(*owner_vk),
                                    e
                                );
                            }
                        }
                    }
                }
            }
        }

        info!("Checking for rooms that need to be subscribed");

        // Only check rooms_awaiting_subscription if WebAPI is available
        let rooms_to_subscribe = if web_api_available {
            SYNC_INFO.with_mut(|sync_info| sync_info.rooms_awaiting_subscription())
        } else {
            std::collections::HashMap::new()
        };
        if web_api_available {
            // The rooms that were due are settled: wake once more for the
            // earliest one still waiting (a pause, or a later request).
            super::response_handler::arm_next_timeout_pass();
        }

        if !rooms_to_subscribe.is_empty() {
            for (owner_vk, state) in &rooms_to_subscribe {
                let contract_key = owner_vk_to_contract_key(owner_vk);
                let contract_id = contract_key.id();

                // Imported rooms have default state with an invalid configuration
                // signature (only the owner can sign it). GET the real state first,
                // then the GET response handler will PUT+subscribe with valid state.
                let needs_get_first = ROOMS
                    .read()
                    .map
                    .get(owner_vk)
                    .is_some_and(|rd| rd.is_awaiting_initial_sync());

                if needs_get_first {
                    // Imported room with default state — GET the real state from the
                    // network first. PUTting the default state would fail because its
                    // configuration signature is invalid (only the owner can sign it).
                    // The GET response handler will merge the retrieved state and then
                    // PUT+subscribe with valid state.
                    info!(
                        "Room {:?} has default state (import), sending GET instead of PUT",
                        MemberId::from(*owner_vk)
                    );

                    SYNC_INFO.with_mut(|sync_info| {
                        sync_info.register_new_room(*owner_vk);
                    });

                    let get_request = ContractRequest::Get {
                        key: *contract_id,
                        return_contract_code: true,
                        subscribe: false,
                        blocking_subscribe: false,
                    };

                    if let Some(web_api) = WEB_API.write().as_mut() {
                        match web_api.send(ClientRequest::ContractOp(get_request)).await {
                            Ok(_) => {
                                info!("Sent GET for imported room {:?}", MemberId::from(*owner_vk));
                                SYNC_INFO.with_mut(|sync_info| {
                                    sync_info
                                        .update_sync_status(owner_vk, RoomSyncStatus::Subscribing);
                                });
                            }
                            Err(e) => {
                                error!(
                                    "Failed to send GET for imported room {:?}: {}",
                                    MemberId::from(*owner_vk),
                                    e
                                );
                                SYNC_INFO.with_mut(|sync_info| {
                                    sync_info.update_sync_status(
                                        owner_vk,
                                        RoomSyncStatus::Error(
                                            ErrorReport::from_client_error_during(
                                                "Couldn't fetch this room",
                                                &e,
                                            ),
                                        ),
                                    );
                                });
                            }
                        }
                    }
                    continue;
                }

                // A re-key merge still owed from an earlier load (its older key
                // did not answer then, freenet/river#769), or the one-time
                // merge from the key the room last re-keyed off (#771): run it
                // alongside the subscribe, asking only the owed keys. Once per
                // load; the room already has state under its current key, so
                // nothing waits on it. Fallible, as in `rooms_awaiting_subscription`: a contended
                // ROOMS skips the retry this time, never panics.
                let owed_merge = ROOMS
                    .try_read()
                    .ok()
                    .and_then(|rooms| rooms.map.get(owner_vk).and_then(owed_rekey_merge));
                if let Some(owed) = owed_merge {
                    start_rekey_merge(*owner_vk, owed, state.clone(), false).await;
                }

                // A room the network should already hold subscribes with a
                // code-free GET instead of re-uploading the contract WASM and
                // its full state on every load (freenet/river#757). The
                // re-seeding PUT below stays the fallback: a GET that finds
                // nothing flips the room to `needs_seed_put`.
                let route = SYNC_INFO.read().subscribe_route(owner_vk);
                if route == SubscribeRoute::Get {
                    info!(
                        "Subscribing to room {:?} via GET (no contract upload)",
                        MemberId::from(*owner_vk)
                    );
                    if let Some(web_api) = WEB_API.write().as_mut() {
                        // Marked outstanding BEFORE the send, so no reply can
                        // ever arrive for a GET not yet recorded as ours.
                        SYNC_INFO.with_mut(|sync_info| sync_info.note_subscribe_get_sent(owner_vk));
                        match web_api
                            .send(ClientRequest::ContractOp(subscribe_get_request(owner_vk)))
                            .await
                        {
                            Ok(_) => {
                                SYNC_INFO.with_mut(|sync_info| {
                                    sync_info
                                        .update_sync_status(owner_vk, RoomSyncStatus::Subscribing);
                                    // This GET subscribes, and nothing else
                                    // runs a pass if its reply never comes.
                                    subscribe_request_sent_in(sync_info, *owner_vk);
                                });
                            }
                            Err(e) => {
                                error!(
                                    "Error sending subscribe GET for room {:?}: {}",
                                    MemberId::from(*owner_vk),
                                    e
                                );
                                SYNC_INFO.with_mut(|sync_info| {
                                    sync_info.take_subscribe_get(owner_vk);
                                    sync_info.update_sync_status(
                                        owner_vk,
                                        RoomSyncStatus::Error(
                                            ErrorReport::from_client_error_during(
                                                "Couldn't fetch this room",
                                                &e,
                                            ),
                                        ),
                                    );
                                });
                            }
                        }
                    } else {
                        warn!("WebAPI became unavailable during processing");
                    }
                    continue;
                }

                info!("Subscribing to room: {:?}", MemberId::from(*owner_vk));

                let put_request = match seed_put_request(owner_vk, state) {
                    Ok(put_request) => put_request,
                    Err(e) => {
                        error!("Not seeding room {:?}: {e}", MemberId::from(*owner_vk));
                        let owner_vk = *owner_vk;
                        SYNC_INFO.with_mut(|sync_info| {
                            sync_info.update_sync_status(
                                &owner_vk,
                                RoomSyncStatus::Error(ErrorReport::new(
                                    super::error_report::LABEL_INVALID_OPERATION,
                                    "Couldn't publish this room: its state could not be normalized",
                                    e,
                                )),
                            );
                        });
                        continue;
                    }
                };
                let client_request = ClientRequest::ContractOp(put_request);

                info!(
                    "Sending PutRequest for room {:?} with contract ID: {}",
                    MemberId::from(*owner_vk),
                    contract_id
                );

                if let Some(web_api) = WEB_API.write().as_mut() {
                    match web_api.send(client_request).await {
                        Ok(_) => {
                            info!("Sent PutRequest for room {:?}", MemberId::from(*owner_vk));
                            // Update the sync status to subscribing using with_mut
                            SYNC_INFO.with_mut(|sync_info| {
                                sync_info.update_sync_status(owner_vk, RoomSyncStatus::Subscribing);
                                // The re-PUT subscribes too: arm its own pass,
                                // so a missing reply cannot strand a held change.
                                subscribe_request_sent_in(sync_info, *owner_vk);
                            });
                        }
                        Err(e) => {
                            // Don't fail the entire process if one room fails
                            error!(
                                "Error sending PutRequest to room {:?}: {}",
                                MemberId::from(*owner_vk),
                                e
                            );
                            // Update sync status to error using with_mut
                            SYNC_INFO.with_mut(|sync_info| {
                                sync_info.update_sync_status(
                                    owner_vk,
                                    RoomSyncStatus::Error(ErrorReport::from_client_error_during(
                                        "Couldn't publish this room",
                                        &e,
                                    )),
                                );
                            });
                        }
                    }
                } else {
                    // This shouldn't happen since we checked at the start
                    warn!("WebAPI became unavailable during processing");
                }
            }
        }

        info!("Checking for rooms to update");

        // Before the snapshot: sponsorships applied earlier are in it.
        let sponsor_mark = crate::components::conversation::newcomer_sponsor::sync_mark();
        // Only check for rooms needing updates if WebAPI is available
        let rooms_to_sync = if web_api_available {
            SYNC_INFO.with_mut(|sync_info| sync_info.needs_to_send_update())
        } else {
            std::collections::HashMap::new()
        };

        crate::util::debug_log(&format!("[sync] {} rooms need sync", rooms_to_sync.len()));
        info!(
            "Found {} rooms that need synchronization",
            rooms_to_sync.len()
        );

        for (room_vk, (mut state, last_synced_state)) in rooms_to_sync {
            info!("Processing room: {:?}", MemberId::from(room_vk));

            // Sanitize: remove any messages with invalid signatures before
            // sending to the contract. This catches messages that were signed
            // by a stale delegate key (e.g., before identity import migration
            // completed) and prevents the contract from rejecting the entire
            // update due to one bad signature.
            let params = ChatRoomParametersV1 { owner: room_vk };
            let removed = crate::signing::remove_unverifiable_messages(&mut state, &params);
            if removed > 0 {
                // Removing messages bypasses cleanup; `prepare_room_update`
                // below normalizes before anything is sent or stored.
                warn!(
                    "Removed {} message(s) with invalid signatures before sync for room {:?}",
                    removed,
                    MemberId::from(room_vk)
                );
                // Persist the cleaned state back to ROOMS
                ROOMS.with_mut(|rooms| {
                    if let Some(rd) = rooms.map.get_mut(&room_vk) {
                        rd.room_state = state.clone();
                    }
                });
            }

            // If sanitization emptied the state, don't send an empty UPDATE —
            // instead, GET fresh state from the network to repopulate.
            let is_empty_after_sanitize = removed > 0
                && state.members.members.is_empty()
                && state.recent_messages.messages.is_empty();
            if is_empty_after_sanitize {
                warn!(
                    "Room {:?} state empty after sanitization, fetching fresh state via GET",
                    MemberId::from(room_vk)
                );
                // Update last_synced_state to the sanitized (empty) state so the
                // next sync cycle doesn't re-trigger sanitization before the GET
                // response arrives.
                SYNC_INFO.with_mut(|sync_info| {
                    sync_info.state_updated(&room_vk, state);
                });
                let contract_key = owner_vk_to_contract_key(&room_vk);
                let get_request = ContractRequest::Get {
                    key: *contract_key.id(),
                    return_contract_code: false,
                    subscribe: false,
                    blocking_subscribe: false,
                };
                if let Some(web_api) = WEB_API.write().as_mut() {
                    if let Err(e) = web_api.send(ClientRequest::ContractOp(get_request)).await {
                        error!(
                            "Failed to GET fresh state for room {:?}: {}",
                            MemberId::from(room_vk),
                            e
                        );
                    }
                }
                continue;
            }

            let contract_key = owner_vk_to_contract_key(&room_vk);

            // Normalize once: the state sent, the state persisted and the
            // baseline stored after the send are this one value.
            let (normalized, update_data) =
                match prepare_room_update(&state, last_synced_state.as_ref(), &params) {
                    Ok(prepared) => prepared,
                    Err(e) => {
                        error!("Not syncing room {:?}: {e}", MemberId::from(room_vk));
                        SYNC_INFO.with_mut(|sync_info| {
                            sync_info.update_sync_status(
                                &room_vk,
                                RoomSyncStatus::Error(ErrorReport::new(
                                    super::error_report::LABEL_INVALID_OPERATION,
                                    "Couldn't sync this room: its state could not be normalized",
                                    e,
                                )),
                            );
                        });
                        continue;
                    }
                };
            if to_cbor_vec(&normalized) != to_cbor_vec(&state) {
                ROOMS.with_mut(|rooms| {
                    if let Some(rd) = rooms.map.get_mut(&room_vk) {
                        rd.room_state = normalized.clone();
                    }
                });
            }
            let state = normalized;
            let update_data = match update_data {
                Some(data) => {
                    match &data {
                        UpdateData::Delta(d) => info!(
                            "Room {:?}: sending delta ({} bytes)",
                            MemberId::from(room_vk),
                            d.as_ref().len(),
                        ),
                        _ => info!(
                            "Room {:?}: no baseline, sending full state",
                            MemberId::from(room_vk),
                        ),
                    }
                    data
                }
                None => {
                    SYNC_INFO.with_mut(|sync_info| {
                        sync_info.state_updated(&room_vk, state);
                    });
                    continue;
                }
            };

            let update_request = ContractRequest::Update {
                key: contract_key,
                data: update_data,
            };

            let client_request = ClientRequest::ContractOp(update_request);

            if let Some(web_api) = WEB_API.write().as_mut() {
                crate::util::debug_log("[sync] sending UPDATE via WebSocket...");
                match web_api.send(client_request).await {
                    Ok(_) => {
                        crate::util::debug_log("[sync] UPDATE sent OK");
                        info!(
                            "Successfully sent update for room: {:?}",
                            MemberId::from(room_vk)
                        );
                        // Only update the last synced state after successfully sending the update
                        SYNC_INFO.with_mut(|sync_info| {
                            sync_info.state_updated(&room_vk, state.clone());
                        });
                        crate::components::conversation::newcomer_sponsor::note_update_sent(
                            room_vk,
                            crate::components::conversation::newcomer_sponsor::Carried::Snapshot(
                                sponsor_mark,
                            ),
                        );
                    }
                    Err(e) => {
                        crate::util::debug_log(&format!("[sync] UPDATE FAILED: {}", e));
                        // Don't fail the entire process if one room fails
                        error!(
                            "Failed to send update for room {:?}: {}",
                            MemberId::from(room_vk),
                            e
                        );
                    }
                }
            } else {
                crate::util::debug_log("[sync] WebAPI unavailable!");
                // This shouldn't happen since we checked at the start
                warn!("WebAPI became unavailable during processing");
            }
        }

        info!("Finished processing all rooms");

        Ok(())
    }

    /// Updates the room state and last_sync_state, should be called after state update received from network.
    ///
    /// IMPORTANT: On WASM targets, the actual state mutation is deferred via setTimeout(0).
    /// This prevents re-entrant signal borrow panics: Dioxus fires subscriber notifications
    /// synchronously during Drop of the write guard, which causes `try_read()` in `use_memo`
    /// closures to fail. When `try_read()` fails, the memo doesn't subscribe to ROOMS and
    /// permanently stops re-evaluating — causing "messages not visible until you post" bugs.
    /// setTimeout(0) breaks out of the WASM call stack, ensuring the write happens in a
    /// clean execution context where no signal borrows are active.
    pub(crate) fn update_room_state(&self, room_owner_vk: &VerifyingKey, state: &ChatRoomStateV1) {
        let room_owner_vk = *room_owner_vk;
        let state = state.clone();
        crate::util::defer(move || {
            Self::update_room_state_inner(room_owner_vk, state);
        });
    }

    /// Inner implementation of update_room_state, runs in a clean execution context on WASM.
    fn update_room_state_inner(room_owner_vk: VerifyingKey, state: ChatRoomStateV1) {
        // Capture data needed for notifications BEFORE the mutable borrow.
        // room_secrets is NOT captured here — see #251 / Codex P3: a state
        // update may carry a back-filled secret AND new private messages in
        // the same payload; the pre-merge map would be stale by the time we
        // try to decrypt the new messages for the notification preview.
        // It's re-captured post-merge + post-repopulate inside `with_mut`.
        //
        // `pre_merge_dm_sigs` mirrors the apply_delta_inner snapshot for
        // issue freenet/river#267 — the full-state merge path needs the
        // same unhide-on-new-inbound-DM behaviour so a refresh GET
        // (after sleep, resubscription, etc.) doesn't leave a hidden
        // thread stuck when a fresh inbound DM lands within the
        // strict-`<=` window. Codex review finding on PR #286.
        let (old_message_ids, self_member_id, member_info_clone, pre_merge_dm_sigs) = {
            let Ok(rooms) = ROOMS.try_read() else {
                warn!("update_room_state: ROOMS is currently borrowed, skipping update");
                return;
            };
            if let Some(room_data) = rooms.map.get(&room_owner_vk) {
                let old_ids: std::collections::HashSet<_> = room_data
                    .room_state
                    .recent_messages
                    .messages
                    .iter()
                    .map(|m| m.id())
                    .collect();
                debug!(
                    "update_room_state: Captured {} old message IDs for room {:?}",
                    old_ids.len(),
                    MemberId::from(room_owner_vk)
                );
                // `None` propagates through the tuple: the consumers below all
                // unpack it with `if let Some(self_id)`, so an unknown identity
                // simply skips the self-relative notification work.
                let self_id = room_data.self_member_id();
                let member_info = room_data.room_state.member_info.clone();
                let dm_sigs: std::collections::HashSet<[u8; 64]> = room_data
                    .room_state
                    .direct_messages
                    .messages
                    .iter()
                    .map(|m| m.sender_signature.to_bytes())
                    .collect();
                (Some(old_ids), self_id, Some(member_info), dm_sigs)
            } else {
                debug!(
                    "update_room_state: Room {:?} not found in ROOMS when capturing old IDs",
                    MemberId::from(room_owner_vk)
                );
                (
                    None,
                    None,
                    None,
                    std::collections::HashSet::<[u8; 64]>::new(),
                )
            }
        };

        // Log incoming state message count
        debug!(
            "update_room_state: Incoming state has {} messages for room {:?}",
            state.recent_messages.messages.len(),
            MemberId::from(room_owner_vk)
        );

        // Will be populated inside with_mut if new messages are detected.
        // Tuple: (new_messages, self_member_id, room_secrets_post_repopulate).
        // room_secrets travels with the notification so the preview can
        // decrypt messages encrypted at a version back-filled in this same
        // update. See #251 / Codex P3.
        type PendingNotification = (Vec<AuthorizedMessageV1>, MemberId, HashMap<u32, [u8; 32]>);
        let mut pending_notification: Option<PendingNotification> = None;
        // Updated member_info captured after state merge (so new sender nicknames are included)
        let mut updated_member_info: Option<MemberInfoV1> = None;
        // Issue freenet/river#267 (full-state path): post-merge inbound
        // DM senders for hidden-thread revival. Same shape as the
        // delta-path local in apply_delta_inner.
        let mut newly_landed_inbound_senders: Vec<(MemberId, u64)> = Vec::new();
        // freenet/river#295 (full-state path): same shape as the delta-path
        // local in apply_delta_inner — a newly-arrived private-room secret may
        // let us finally seal & publish our own member_info.
        let mut pending_member_info_heal: Option<AuthorizedMemberInfo> = None;
        // Set inside with_mut when a DM purge this device signed was missing
        // from the room's winning envelope and was re-signed into local state
        // (`RoomData::heal_own_purges`); the room is marked for sync after.
        let mut purges_healed = false;
        let room_owner_copy = room_owner_vk;

        ROOMS.with_mut(|rooms| {
            if let Some(room_data) = rooms.map.get_mut(&room_owner_vk) {
                // Log member info versions before merge
                debug!(
                    "Before merge - Local member info versions ({} items):",
                    room_data.room_state.member_info.member_info.len()
                );
                for info in &room_data.room_state.member_info.member_info {
                    debug!(
                        "  Member: {:?}, Version: {}, Nickname: {}",
                        info.member_info.member_id,
                        info.member_info.version,
                        info.member_info.preferred_nickname
                    );
                }

                debug!(
                    "Before merge - Incoming state member info versions ({} items):",
                    state.member_info.member_info.len()
                );
                for info in &state.member_info.member_info {
                    debug!(
                        "  Member: {:?}, Version: {}, Nickname: {}",
                        info.member_info.member_id,
                        info.member_info.version,
                        info.member_info.preferred_nickname
                    );
                }

                // Update the room state by merging the new state with the
                // existing one.
                //
                // This used to pass a cheap `ChatRoomStateV1::default()`
                // sentinel as `parent_state`, on the (then-true) premise that
                // every field's `summarize`/`delta` declared the arg
                // `_parent_state`. That premise is DEAD: `MessagesV1::summarize`
                // now reads `max_recent_messages` from it to size the retention
                // horizon. Under the sentinel it would read the DEFAULT cap
                // instead of the room's, understate the horizon, and re-open the
                // resend loop the horizon exists to close.
                //
                // `merge_uses_room_state_as_parent_so_horizon_is_correct` pins
                // this. The `apply_delta` leg still takes the sentinel — see the
                // `apply_delta_inner` call site — because the macro ignores its
                // outer `_parent_state` there and clones `self` per field.
                match merge_incoming_state(
                    &mut room_data.room_state,
                    &ChatRoomParametersV1 {
                        owner: room_owner_vk,
                    },
                    &state,
                ) {
                    Ok(_) => {
                        // For private rooms, rebuild actions_state with decrypted content
                        let is_private = room_data.room_state.configuration.configuration.privacy_mode
                            == PrivacyMode::Private;
                        if is_private {
                            // #251: bring `room_data.secrets` up to date with any
                            // encrypted blobs that this state update carried in
                            // for us (e.g. the delegate's PR #245 back-fill on
                            // join, or a rotation). Must run BEFORE the
                            // action_state rebuild below, which reads
                            // `get_secret_for_version`.
                            let new_secrets = room_data.repopulate_secrets_from_state();
                            if new_secrets > 0 {
                                debug!(
                                    "update_room_state: decrypted {} new room secret(s) for {:?}",
                                    new_secrets,
                                    MemberId::from(room_owner_vk)
                                );
                                // freenet/river#295: see the matching comment
                                // in apply_delta_inner. The secret that just
                                // arrived may let us finally seal our own
                                // nickname and stop rendering as "Unknown".
                                pending_member_info_heal =
                                    room_data.build_member_info_heal(&room_data.room_state);
                            }

                            // Re-derive actions_state with decrypted payloads
                            // (merge only processes public actions). See #310.
                            room_data.rebuild_private_actions_state();
                        }

                        // The owner's own record must carry its post-quantum
                        // key, public room or private: new secret versions
                        // wait for it (`pq_secrets::owner_holds_key`) and DMs
                        // to the owner are sealed to it. The GET-path heal
                        // runs only on load, so a lost owner key UPDATE is
                        // sent again here. `None` once the record carries it.
                        if pending_member_info_heal.is_none() && room_data.is_owned_here() {
                            pending_member_info_heal =
                                room_data.build_member_info_heal(&room_data.room_state);
                        }

                        // Log member info versions after merge
                        debug!(
                            "After merge - Updated member info versions ({} items):",
                            room_data.room_state.member_info.member_info.len()
                        );
                        for info in &room_data.room_state.member_info.member_info {
                            debug!(
                                "  Member: {:?}, Version: {}, Nickname: {}",
                                info.member_info.member_id,
                                info.member_info.version,
                                info.member_info.preferred_nickname
                            );
                        }

                        // Keep cached self membership data up to date
                        let params = ChatRoomParametersV1 { owner: room_owner_vk };
                        room_data.capture_self_membership_data(&params);

                        purges_healed = room_data.heal_own_purges();

                        // Issue freenet/river#267 (full-state path):
                        // diff post-merge DM signatures against the
                        // pre-merge snapshot to find genuinely new
                        // inbound DMs and queue an unhide for each
                        // sender. Mirrors the apply_delta_inner path
                        // exactly. Codex review finding on PR #286 —
                        // without this, a hidden thread that receives
                        // a new inbound DM via a refresh GET (after
                        // sleep / resubscription) stays archived even
                        // though a new message arrived.
                        let self_id_for_unhide = self_member_id;
                        if let Some(self_id) = self_id_for_unhide {
                            for msg in &room_data.room_state.direct_messages.messages {
                                let sig_bytes = msg.sender_signature.to_bytes();
                                if pre_merge_dm_sigs.contains(&sig_bytes) {
                                    continue;
                                }
                                if msg.message.recipient != self_id {
                                    continue;
                                }
                                if msg.message.sender == self_id {
                                    continue;
                                }
                                newly_landed_inbound_senders
                                    .push((msg.message.sender, msg.message.timestamp));
                            }
                        }

                        // Make sure the room is registered in SYNC_INFO and update the
                        // baseline to the INCOMING contract state (not the post-merge state).
                        // The incoming state represents what the contract currently has.
                        // If we used the post-merge state (which includes any pending local
                        // changes), needs_to_send_update() would see states_match==true and
                        // skip sending the user's pending changes. By using the incoming state,
                        // local changes remain as a detectable diff above the baseline.
                        SYNC_INFO.with_mut(|sync_info| {
                            sync_info.register_new_room(room_owner_vk);
                            sync_info.update_last_synced_state(&room_owner_vk, &state);
                        });

                        // Check if initial sync was already complete before this update
                        let was_sync_complete = INITIAL_SYNC_COMPLETE.read().contains(&room_owner_vk);

                        // Mark initial sync complete for this room (enables notifications)
                        mark_initial_sync_complete(&room_owner_vk);

                        // Detect new messages - store for notification AFTER with_mut completes
                        // (notify_new_messages calls ROOMS.read() internally, causing deadlock if called here)
                        if let (Some(old_ids), Some(self_id), Some(_member_info)) =
                            (&old_message_ids, self_member_id, &member_info_clone)
                        {
                            let new_messages: Vec<_> = room_data
                                .room_state
                                .recent_messages
                                .messages
                                .iter()
                                .filter(|m| !old_ids.contains(&m.id()))
                                .cloned()
                                .collect();

                            if !new_messages.is_empty() {
                                info!(
                                    "Detected {} new messages in state update for room {:?}",
                                    new_messages.len(),
                                    MemberId::from(room_owner_vk)
                                );

                                // Only record receive times after initial sync — during
                                // initial load, messages may have arrived long ago
                                if was_sync_complete {
                                    let new_msg_ids: Vec<_> = new_messages.iter().map(|m| m.id()).collect();
                                    record_receive_times(&new_msg_ids);
                                }

                                // Store for notification after with_mut completes
                                // Capture member_info from the UPDATED state so new sender nicknames are included.
                                // Capture room_secrets AFTER the merge + repopulate
                                // above so the notification preview can decrypt
                                // messages whose secret was back-filled in this
                                // update. See #251 / Codex P3.
                                updated_member_info = Some(room_data.room_state.member_info.clone());
                                let room_secrets = room_data.secrets.clone();
                                pending_notification = Some((new_messages, self_id, room_secrets));
                            } else {
                                info!(
                                    "No new messages detected for room {:?} (old_ids: {}, post-merge: {})",
                                    MemberId::from(room_owner_vk),
                                    old_ids.len(),
                                    room_data.room_state.recent_messages.messages.len()
                                );
                            }
                        }

                        // Persist to delegate so state survives refresh.
                        // `safe_spawn_local`: spawned from inside a signal
                        // write (dioxus-signal-safety), and a no-op natively.
                        crate::util::safe_spawn_local(async {
                            if let Err(e) = save_rooms_to_delegate().await {
                                error!("Failed to save rooms to delegate after state update: {}", e);
                            }
                        });
                    }
                    Err(e) => {
                        error!("Failed to merge room state: {}", e);
                    }
                }
            } else {
                warn!("Room not found in rooms map for update_room_state. This can happen if we receive an update before the room is fully initialized.");
                // We cannot create a room here because we don't have the self_sk (signing key)
                // Instead, we should request the full state with a GET reques
                // This is handled by registering the room in SYNC_INFO which will trigger a GET request in the next sync cycle

                // Register the room in SYNC_INFO to trigger a GET request
                SYNC_INFO.with_mut(|sync_info| {
                    sync_info.register_new_room(room_owner_vk);
                });

                info!("Registered room {:?} for GET request after receiving update without existing room data", MemberId::from(room_owner_vk));
            }
        });

        // Issue freenet/river#267 (full-state path): unhide any thread
        // whose post-merge DM set gained a new inbound DM from the
        // peer. Symmetric with the apply_delta_inner path. Codex
        // review finding on PR #286.
        //
        // Issue freenet/river#526: this path is the WORSE of the two. Its
        // pre-merge snapshot is empty whenever the room is present in `ROOMS`
        // but its DM state has not hydrated yet — a full-state GET can land
        // first. Every DM in the incoming state then reads as newly landed,
        // so the old unconditional unhide destroyed EVERY archive in the room
        // at once. (The room-NOT-found branch above is inert for a different
        // reason: it nulls `self_member_id` too, so the collection loop is
        // skipped entirely and no sender is ever gathered.)
        //
        // Now the timestamps decide: an already-existing DM is at or below
        // the pair's cutoff, so it cannot revive the thread, and a pair whose
        // archive entry has not hydrated yet is inert with no tombstone
        // written.
        for (sender, dm_ts) in fold_newly_landed_to_max_ts(newly_landed_inbound_senders) {
            crate::components::app::chat_delegate::unhide_dm_thread_if_dm_is_newer(
                room_owner_vk,
                sender,
                dm_ts,
            );
        }

        // freenet/river#295 (full-state path): publish the self-heal built
        // above once a private-room secret arrived via this state update.
        // Symmetric with the apply_delta_inner path.
        if let Some(heal_info) = pending_member_info_heal {
            send_member_info_heal_update(room_owner_vk, heal_info);
        }
        if purges_healed {
            crate::components::app::mark_needs_sync(room_owner_vk);
        }

        // Update document title after ROOMS.with_mut completes (update_document_title calls ROOMS.read())
        update_document_title();

        // Now safe to call notify_new_messages (it calls ROOMS.read() internally)
        // Use updated_member_info (captured after state merge) so new sender nicknames are included.
        // room_secrets travels in `pending_notification` so it reflects the
        // post-repopulate state (see #251 / Codex P3).
        if let (Some((new_messages, self_id, room_secrets)), Some(member_info)) = (
            pending_notification,
            updated_member_info.or(member_info_clone),
        ) {
            notify_new_messages(
                &room_owner_copy,
                &new_messages,
                self_id,
                &member_info,
                &room_secrets,
            );
        }
    }

    /// Refresh all room states by sending GET requests.
    /// This is used after PC suspension/wake to catch any updates that were missed
    /// while the page was hidden or the machine was suspended.
    pub async fn refresh_all_rooms(&self) -> Result<(), SynchronizerError> {
        info!("Refreshing all rooms to catch missed updates");

        // Check if WebAPI is available
        let web_api_available = WEB_API.read().is_some();
        if !web_api_available {
            warn!("WebAPI not available, skipping room refresh");
            return Err(SynchronizerError::ApiNotInitialized);
        }

        // Collect all room owner keys that we're currently tracking
        let room_owners: Vec<VerifyingKey> = ROOMS.read().map.keys().copied().collect();

        if room_owners.is_empty() {
            info!("No rooms to refresh");
            return Ok(());
        }

        info!("Refreshing {} rooms", room_owners.len());

        for owner_vk in room_owners {
            let contract_key = owner_vk_to_contract_key(&owner_vk);

            // Send a GET request to fetch the current state
            // This will trigger a response that merges any missed updates
            let get_request = ContractRequest::Get {
                key: *contract_key.id(),
                return_contract_code: false,
                subscribe: false, // Already subscribed, just need the state
                blocking_subscribe: false,
            };

            let client_request = ClientRequest::ContractOp(get_request);

            if let Some(web_api) = WEB_API.write().as_mut() {
                match web_api.send(client_request).await {
                    Ok(_) => {
                        info!(
                            "Sent refresh GET request for room {:?}",
                            MemberId::from(owner_vk)
                        );
                    }
                    Err(e) => {
                        // Don't fail the entire refresh if one room fails
                        error!(
                            "Error sending refresh GET for room {:?}: {}",
                            MemberId::from(owner_vk),
                            e
                        );
                    }
                }
            } else {
                warn!("WebAPI became unavailable during refresh");
                return Err(SynchronizerError::ApiNotInitialized);
            }
        }

        info!("Finished sending refresh requests for all rooms");
        Ok(())
    }

    /// Fetch the current state of a contract via GET request.
    /// Used after successful subscribe to ensure we have the latest state,
    /// since delegate storage may contain stale data from a previous session.
    pub async fn get_contract_state(
        &self,
        contract_key: &ContractKey,
    ) -> Result<(), SynchronizerError> {
        info!("Fetching current state for contract: {}", contract_key.id());

        let get_request = ContractRequest::Get {
            key: *contract_key.id(),
            return_contract_code: false,
            subscribe: false,
            blocking_subscribe: false,
        };

        let client_request = ClientRequest::ContractOp(get_request);

        if let Some(web_api) = WEB_API.write().as_mut() {
            match web_api.send(client_request).await {
                Ok(_) => {
                    info!("Sent GET request for contract: {}", contract_key.id());
                    Ok(())
                }
                Err(e) => {
                    error!("Failed to send GET request for contract: {}", e);
                    Err(SynchronizerError::ClientApiError(e.to_string()))
                }
            }
        } else {
            warn!("WebAPI not available for GET request");
            Err(SynchronizerError::ApiNotInitialized)
        }
    }

    /// Subscribe to a contract after a successful GET or PUT operation
    pub async fn subscribe_to_contract(
        &self,
        contract_key: &ContractKey,
    ) -> Result<(), SynchronizerError> {
        info!("Subscribing to contract with key: {}", contract_key.id());

        let subscribe_request = ContractRequest::Subscribe {
            key: *contract_key.id(), // Subscribe uses ContractInstanceId
            summary: None,
        };

        let client_request = ClientRequest::ContractOp(subscribe_request);

        if let Some(web_api) = WEB_API.write().as_mut() {
            match web_api.send(client_request).await {
                Ok(_) => {
                    info!(
                        "Successfully sent subscription request for contract: {}",
                        contract_key.id()
                    );
                    Ok(())
                }
                Err(e) => {
                    error!("Failed to send subscription request: {}", e);
                    let parts = super::error_report::analyse_client_error(&e);
                    Err(SynchronizerError::SubscribeSendFailed {
                        summary: parts.summary,
                        raw: e.to_string(),
                        detail: parts.detail,
                    })
                }
            }
        } else {
            warn!("WebAPI not available, skipping subscription");
            Err(SynchronizerError::ApiNotInitialized)
        }
    }
}

/// Stores information about a contract being synchronized
#[derive(Clone)]
pub struct ContractSyncInfo {
    pub owner_vk: VerifyingKey,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use freenet_scaffold::util::FastHash;
    use river_core::room_state::direct_messages::DmRetentionHorizon;
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use std::time::SystemTime;

    /// Every `ChatRoomStateV1Delta` field that is `Some`, by name.
    ///
    /// The outbound tests build `current` and `baseline` differing in EXACTLY
    /// one field, so the whole delta must be exactly that one field. Asserting
    /// per-field instead would miss the failure mode where `outbound_summary`
    /// over-clears some OTHER field: e.g. adding `summary.bans.clear()` makes
    /// every outgoing update re-send the full ban list forever, and a test that
    /// only reads `delta.recent_messages` never notices.
    fn populated_delta_fields(d: &ChatRoomStateV1Delta) -> Vec<&'static str> {
        [
            ("configuration", d.configuration.is_some()),
            ("bans", d.bans.is_some()),
            ("members", d.members.is_some()),
            ("member_info", d.member_info.is_some()),
            ("secrets", d.secrets.is_some()),
            ("recent_messages", d.recent_messages.is_some()),
            ("direct_messages", d.direct_messages.is_some()),
            ("upgrade", d.upgrade.is_some()),
            ("version", d.version.is_some()),
        ]
        .into_iter()
        .filter(|(_, populated)| *populated)
        .map(|(name, _)| name)
        .collect()
    }

    /// Populate `members` and `bans` so the whole-delta assertion in the
    /// outbound tests actually has something to bite on.
    ///
    /// Without this, `create_test_room()` leaves both empty, so over-clearing
    /// `summary.bans` in `outbound_summary` produces no ban delta (there are no
    /// bans to offer) and the assertion passes vacuously — which is exactly what
    /// happened on the first attempt at that assertion.
    fn add_members_and_bans(state: &mut ChatRoomStateV1, owner_sk: &SigningKey) {
        use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
        use river_core::room_state::member::{AuthorizedMember, Member, MembersV1};
        use std::time::Duration;

        let owner_id = MemberId::from(&owner_sk.verifying_key());
        let mut members = Vec::new();
        for seed in [41u8, 42, 43] {
            let sk = SigningKey::from_bytes(&[seed; 32]);
            members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: sk.verifying_key(),
                },
                owner_sk,
            ));
        }
        let banned = MemberId::from(&SigningKey::from_bytes(&[44u8; 32]).verifying_key());
        state.members = MembersV1 { members };
        state.bans = BansV1(vec![AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(4_000)).into(),
                banned_user: banned,
            },
            owner_id,
            owner_sk,
        )]);
    }

    fn create_test_room() -> (ChatRoomStateV1, ChatRoomParametersV1, SigningKey) {
        let owner_sk = SigningKey::generate(&mut rand::thread_rng());
        let owner_vk = owner_sk.verifying_key();
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let state = ChatRoomStateV1::default();
        (state, params, owner_sk)
    }

    fn add_message(state: &mut ChatRoomStateV1, author_sk: &SigningKey, content: &str) {
        let msg = MessageV1 {
            room_owner: state.configuration.configuration.owner_member_id,
            author: MemberId::from(&author_sk.verifying_key()),
            content: RoomMessageBody::public(content.to_string()),
            time: SystemTime::now().into(),
        };
        let authorized = AuthorizedMessageV1::new(msg, author_sk);
        state.recent_messages.messages.push(authorized);
    }

    /// A local snapshot with its messages out of order: `verify` accepts it,
    /// cleanup sorts it.
    fn unsorted_room() -> (ChatRoomStateV1, ChatRoomParametersV1) {
        use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        let (mut state, params, owner_sk) = create_test_room();
        state.configuration = AuthorizedConfigurationV1::new(
            Configuration {
                owner_member_id: params.owner_id(),
                ..Default::default()
            },
            &owner_sk,
        );
        for (secs, text) in [(20, "second"), (10, "first")] {
            state
                .recent_messages
                .messages
                .push(AuthorizedMessageV1::new(
                    MessageV1 {
                        room_owner: params.owner_id(),
                        author: params.owner_id(),
                        content: RoomMessageBody::public(text.to_string()),
                        time: (SystemTime::UNIX_EPOCH
                            + std::time::Duration::from_secs(1_700_000_000 + secs))
                        .into(),
                    },
                    &owner_sk,
                ));
        }
        state.verify(&state, &params).unwrap();
        (state, params)
    }

    /// `whole_state_put_bytes` sends the normalized state, not the raw one.
    #[test]
    fn whole_state_put_bytes_sends_the_normalized_state() {
        let (raw, params) = unsorted_room();
        let bytes = crate::util::whole_state_put_bytes(&params.owner, &raw).unwrap();
        assert_ne!(bytes, to_cbor_vec(&raw), "the raw state was sent");
        assert_eq!(bytes, to_cbor_vec(&raw.normalized(&params).unwrap()));
    }

    /// `process_rooms` stores as the baseline the state `prepare_room_update`
    /// returns, so the baseline is byte-identical to the full state it sent,
    /// and the next delta against it carries only what is new.
    #[test]
    fn the_stored_baseline_is_the_state_that_was_sent() {
        let (raw, params) = unsorted_room();
        let (baseline, data) = prepare_room_update(&raw, None, &params).unwrap();
        let Some(UpdateData::State(sent)) = data else {
            panic!("expected a full-state update");
        };
        assert_eq!(sent.as_ref(), to_cbor_vec(&baseline).as_slice());
        assert_ne!(
            to_cbor_vec(&raw),
            to_cbor_vec(&baseline),
            "the raw state was kept"
        );
        let (_, next) = prepare_room_update(&baseline, Some(&baseline), &params).unwrap();
        assert!(
            next.is_none(),
            "nothing new to send against the stored baseline"
        );
    }

    /// `process_rooms` sends, persists and stores as the baseline the one
    /// value `prepare_room_update` returned (source pin: the store after the
    /// send must use the rebound, normalized `state`).
    #[test]
    fn process_rooms_uses_one_normalized_state() {
        let src = include_str!("room_synchronizer.rs");
        let body: String = src
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        let prepare = body
            .find("matchprepare_room_update(&state,last_synced_state.as_ref(),&params)")
            .expect("process_rooms must prepare the update from the room state");
        let rebind = body[prepare..]
            .find("letstate=normalized;")
            .map(|i| prepare + i)
            .expect("process_rooms must continue with the normalized state");
        let stored = body[rebind..]
            .find("sync_info.state_updated(&room_vk,state.clone());")
            .expect("the baseline must be stored after the send");
        assert!(stored > 0);
    }

    /// A full-state UPDATE (no baseline) carries the normalized state:
    /// freenet-core validates it before merging.
    #[test]
    fn a_full_state_update_carries_the_normalized_state() {
        let (raw, params) = unsorted_room();
        let Some(UpdateData::State(bytes)) = compute_update_data(&raw, None, &params).unwrap()
        else {
            panic!("expected a full-state update");
        };
        assert_eq!(
            bytes.as_ref(),
            to_cbor_vec(&strip_upgrade_pointer(&raw).normalized(&params).unwrap()).as_slice()
        );
    }

    /// An incoming state under an older configuration with a higher
    /// `max_user_bans`, into a local state already on the lowered cap: within
    /// one delta's bound it merges and the lowered cap keeps what it keeps;
    /// over it, it is refused, as the whole-state merge refuses it
    /// (freenet/river#703).
    #[test]
    fn merge_incoming_state_holds_a_lower_ranked_state_to_the_local_bounds() {
        use river_core::room_state::ban::{
            AuthorizedUserBan, BansV1, UserBan, MIN_BANS_DELTA_BOUND,
        };
        use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        let (_, params, owner_sk) = create_test_room();
        let owner_id = params.owner_id();
        let config = |version: u32, max_user_bans: usize| {
            AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    configuration_version: version,
                    max_user_bans,
                    ..Default::default()
                },
                &owner_sk,
            )
        };
        let held = MIN_BANS_DELTA_BOUND;
        let bans = (0..held as u64)
            .map(|i| {
                let target = SigningKey::from_bytes(&{
                    let mut b = [9u8; 32];
                    b[..8].copy_from_slice(&i.to_le_bytes());
                    b
                });
                AuthorizedUserBan::new(
                    UserBan {
                        owner_member_id: owner_id,
                        banned_at: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i))
                            .into(),
                        banned_user: MemberId::from(&target.verifying_key()),
                    },
                    owner_id,
                    &owner_sk,
                )
            })
            .collect();
        let mut incoming = ChatRoomStateV1 {
            configuration: config(1, held),
            bans: BansV1(bans),
            ..Default::default()
        };
        incoming.post_apply_cleanup(&params).unwrap();
        let mut local = ChatRoomStateV1 {
            configuration: config(2, 2),
            ..Default::default()
        };
        let base = local.clone();
        merge_incoming_state(&mut local, &params, &incoming)
            .expect("an incoming state within the bound merges");
        assert_eq!(local.bans.0.len(), 2);
        local.verify(&local, &params).unwrap();

        let mut over = incoming.clone();
        over.configuration = config(1, held + 3);
        over.bans.0.extend((0..3u64).map(|i| {
            AuthorizedUserBan::new(
                UserBan {
                    owner_member_id: owner_id,
                    banned_at: (SystemTime::UNIX_EPOCH
                        + std::time::Duration::from_secs(10_000 + i))
                    .into(),
                    banned_user: MemberId::from(
                        &SigningKey::from_bytes(&[200 + i as u8; 32]).verifying_key(),
                    ),
                },
                owner_id,
                &owner_sk,
            )
        }));
        let mut refused = base.clone();
        assert!(merge_incoming_state(&mut refused, &params, &over).is_err());
    }

    #[test]
    fn no_baseline_returns_full_state() {
        let (state, params, _) = create_test_room();
        let result = compute_update_data(&state, None, &params).unwrap();
        assert!(matches!(result, Some(UpdateData::State(_))));
    }

    #[test]
    fn identical_states_returns_none() {
        let (state, params, _) = create_test_room();
        let result = compute_update_data(&state, Some(&state), &params).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn changed_state_returns_delta() {
        let (state, params, owner_sk) = create_test_room();
        let baseline = state.clone();

        let mut current = state;
        add_message(&mut current, &owner_sk, "hello");

        let result = compute_update_data(&current, Some(&baseline), &params).unwrap();
        assert!(matches!(result, Some(UpdateData::Delta(_))));
    }

    #[test]
    fn delta_is_smaller_than_full_state() {
        let (mut state, params, owner_sk) = create_test_room();
        for i in 0..10 {
            add_message(&mut state, &owner_sk, &format!("message {}", i));
        }
        let baseline = state.clone();

        let mut current = state;
        add_message(&mut current, &owner_sk, "new message");

        let delta = compute_update_data(&current, Some(&baseline), &params)
            .unwrap()
            .unwrap();
        let full = compute_update_data(&current, None, &params)
            .unwrap()
            .unwrap();

        let delta_size = match &delta {
            UpdateData::Delta(d) => d.as_ref().len(),
            _ => panic!("expected delta"),
        };
        let full_size = match &full {
            UpdateData::State(s) => s.as_ref().len(),
            _ => panic!("expected state"),
        };

        assert!(
            delta_size < full_size,
            "delta ({} bytes) should be smaller than full state ({} bytes)",
            delta_size,
            full_size
        );
    }

    /// Build an owner-signed upgrade pointer to `target` (for #427 P2-2 tests).
    fn owner_upgrade_pointer(
        owner_sk: &SigningKey,
        target: [u8; 32],
    ) -> river_core::room_state::upgrade::OptionalUpgradeV1 {
        use river_core::room_state::upgrade::{AuthorizedUpgradeV1, OptionalUpgradeV1, UpgradeV1};
        let upgrade = UpgradeV1 {
            owner_member_id: MemberId::from(&owner_sk.verifying_key()),
            version: 1,
            new_chatroom_address: blake3::Hash::from(target),
        };
        OptionalUpgradeV1(Some(AuthorizedUpgradeV1::new(upgrade, owner_sk)))
    }

    /// P2-2 (freenet/river#427): the composite sync DELTA never carries an
    /// upgrade pointer, even when the local state absorbed one — otherwise every
    /// sync tick would re-emit the (now backward) pointer onto the current
    /// contract, re-poisoning it. Real changes (the new message) still ship.
    #[test]
    fn compute_update_data_delta_omits_upgrade_pointer() {
        let (baseline, params, owner_sk) = create_test_room();
        let mut current = baseline.clone();
        add_message(&mut current, &owner_sk, "hello");
        current.upgrade = owner_upgrade_pointer(&owner_sk, [9u8; 32]);

        let data = compute_update_data(&current, Some(&baseline), &params)
            .unwrap()
            .expect("a changed state must yield an update");
        let UpdateData::Delta(bytes) = data else {
            panic!("expected a delta");
        };
        let delta: ChatRoomStateV1Delta =
            ciborium::de::from_reader(bytes.as_ref()).expect("delta must decode");
        assert!(
            delta.upgrade.is_none(),
            "the composite sync delta must NOT carry an upgrade pointer (#427 P2-2)"
        );
        assert!(
            delta.recent_messages.is_some(),
            "the real change (the new message) must still ship in the delta"
        );
    }

    /// P2-2: the full-state sync fallback (no baseline) also strips the upgrade
    /// pointer, while preserving the rest of the state.
    #[test]
    fn compute_update_data_state_omits_upgrade_pointer() {
        let (mut current, params, owner_sk) = create_test_room();
        add_message(&mut current, &owner_sk, "hello");
        current.upgrade = owner_upgrade_pointer(&owner_sk, [9u8; 32]);

        let data = compute_update_data(&current, None, &params)
            .unwrap()
            .expect("full state");
        let UpdateData::State(bytes) = data else {
            panic!("expected a full state");
        };
        let state: ChatRoomStateV1 =
            ciborium::de::from_reader(bytes.as_ref()).expect("state must decode");
        assert!(
            state.upgrade.0.is_none(),
            "the full-state sync must NOT carry an upgrade pointer (#427 P2-2)"
        );
        assert_eq!(
            state.recent_messages.messages.len(),
            1,
            "the message must survive the strip"
        );
    }

    /// P2-2: the shared strip helper clears the pointer and leaves the rest of
    /// the state intact.
    #[test]
    fn strip_upgrade_pointer_clears_pointer() {
        let (mut current, _params, owner_sk) = create_test_room();
        add_message(&mut current, &owner_sk, "hi");
        current.upgrade = owner_upgrade_pointer(&owner_sk, [9u8; 32]);
        assert!(current.upgrade.0.is_some());

        let cleaned = strip_upgrade_pointer(&current);
        assert!(cleaned.upgrade.0.is_none());
        assert_eq!(cleaned.recent_messages.messages.len(), 1);
    }

    /// P2-2 source pin (freenet/river#427): the forward-write discipline in
    /// `process_rooms`. The imported-room seed PUT strips the pointer, while the
    /// ONE legitimate publish — the owner's pointer on the OLD contract — is
    /// left intact. A future refactor dropping the strip, or accidentally
    /// stripping the owner publish, would silently re-regress. We cannot drive
    /// the async signal path in a unit test, so this is a source-text pin
    /// (mirrors `apply_delta_inner_revives_hidden_thread_for_inbound_dm_sender`).
    #[test]
    fn forward_write_upgrade_pointer_discipline_pinned() {
        let src = include_str!("room_synchronizer.rs");
        assert!(
            src.contains("to_cbor_vec(&strip_upgrade_pointer(state))"),
            "the imported-room seed PUT must strip the upgrade pointer (#427 P2-2)"
        );
        assert!(
            src.contains("upgrade: Some(authorized_upgrade)"),
            "the owner-only OLD-contract upgrade delta must still publish the pointer \
             (the one legitimate publish — #427 P2-2)"
        );
        // freenet/river#974 design section 7: never write policy-bearing state
        // to an old key. An old WASM drops `public_admission` on decode, so a
        // configuration carrying one would fail its owner signature there. The
        // write to the old contract must carry the upgrade pointer and nothing
        // else.
        // The needle is assembled from two pieces so this test's own text
        // does not contain it (a plain literal here would match itself).
        let squashed: String = src.split_whitespace().collect();
        let needle = [
            "ChatRoomStateV1Delta{",
            "upgrade:Some(authorized_upgrade),..Default::default()}",
        ]
        .concat();
        assert!(
            squashed.contains(&needle),
            "the OLD-contract write must be a delta holding only the upgrade pointer"
        );
    }

    // -----------------------------------------------------------------
    // Issue freenet/river#267 regression guard:
    //
    // The DM rail filter uses strict-`<=` against `hidden_at_ts` (see
    // `chat_delegate::is_thread_hidden`), so an inbound DM whose
    // timestamp falls exactly on the cutoff (same unix-second as the
    // hide, or clock skew) leaves the thread hidden. The fix is an
    // explicit `unhide_dm_thread(owner_vk, sender)` call from the
    // inbound delta path in `apply_delta_inner`, mirroring the
    // outbound-send unhide in `dm_thread_modal::do_send` and
    // `direct_messages::send_structured_dm`.
    //
    // We can't unit-test the full delta path without standing up the
    // Dioxus runtime + ROOMS signal, so this is a source-text pin:
    // the wiring MUST extract inbound senders from the delta and feed
    // them into `unhide_dm_thread`. A future refactor that drops the
    // call site would otherwise silently re-regress #267.
    // -----------------------------------------------------------------
    #[test]
    fn apply_delta_inner_revives_hidden_thread_for_inbound_dm_sender() {
        // Slice at the function head so this pin genuinely scopes to
        // `apply_delta_inner` — without it, wiring present only in
        // `update_room_state_inner` would satisfy every assertion below while
        // the delta path had none.
        let whole = production_source_whitespace_stripped();
        let split_at = whole
            .find("fnapply_delta_inner(")
            .expect("apply_delta_inner must exist in this file");
        let tail = &whole[split_at..];
        let end = tail
            .find("fnupdate_room_state_inner(")
            .unwrap_or(tail.len());
        let src = &tail[..end];
        // The unhide MUST be computed from the post-merge signature
        // diff, NOT from the raw delta. The raw delta can carry
        // re-deliveries that the contract silently drops; firing
        // unhide on those would un-archive a thread the user just hid
        // every time the network re-synced.
        assert!(
            src.contains("newly_landed_inbound_senders"),
            "apply_delta_inner must collect newly-landed (post-merge) inbound \
             DM senders, not raw delta entries, so re-deliveries don't \
             spuriously un-archive a freshly-hidden thread (#267)."
        );
        assert!(
            src.contains("pre_merge_dm_sigs"),
            "apply_delta_inner must snapshot pre-merge DM signatures so it \
             can diff against the post-merge set to find genuinely new DMs (#267)."
        );
        assert!(
            src.contains(&gated_unhide_needle()),
            "apply_delta_inner must route each newly-landed inbound DM through \
             unhide_dm_thread_if_dm_is_newer so a hidden thread is revived when \
             the DM is past the archive cutoff (#267)."
        );
    }

    /// Needle for the GATED unhide call, assembled at runtime so this pin
    /// cannot match its own source text via `include_str!` (the trap the
    /// pre-#526 version of these tests fell into: it searched for a literal
    /// that its own assertion contained, making it vacuous).
    fn gated_unhide_needle() -> String {
        format!(
            "chat_delegate::{}{}",
            "unhide_dm_thread_if_dm_is_newer", "("
        )
    }

    /// Needle for the UNCONDITIONAL unhide call, assembled the same way.
    ///
    /// Deliberately NOT prefixed with `chat_delegate::`: every other caller in
    /// the codebase imports the function and calls it bare
    /// (`dm_rail_section.rs`, `dm_thread_modal.rs`, `direct_messages.rs`), so
    /// a fully-qualified-only needle would miss the most likely re-regression
    /// — someone adding a `use` and a bare call. Safe against false positives
    /// because the gated name has `_if_dm_is_newer` between `thread` and `(`.
    fn unconditional_unhide_needle() -> String {
        format!("{}{}", "unhide_dm_thread", "(")
    }

    /// freenet/river#757: the re-seed PUT must still upload the contract code
    /// and the full state and subscribe — it is what recovers a room the
    /// network lost — while the code-free subscribe GET must not ask for the
    /// code back and must subscribe.
    #[test]
    fn seed_put_and_subscribe_get_requests_have_the_right_shape() {
        let (state, params, _sk) = create_test_room();
        let owner = params.owner;
        let expected_id = *owner_vk_to_contract_key(&owner).id();

        match seed_put_request(&owner, &state).expect("a test room normalizes") {
            ContractRequest::Put {
                contract,
                state: put_state,
                subscribe,
                ..
            } => {
                assert!(subscribe, "the seed PUT must subscribe");
                assert_eq!(*contract.key().id(), expected_id);
                assert_eq!(
                    contract.data(),
                    ROOM_CONTRACT_WASM,
                    "the seed PUT must carry the room-contract WASM"
                );
                let sent: ChatRoomStateV1 =
                    ciborium::de::from_reader(put_state.as_ref()).expect("state decodes");
                assert_eq!(sent, strip_upgrade_pointer(&state));
            }
            other => panic!("expected a Put, got {other:?}"),
        }

        match subscribe_get_request(&owner) {
            ContractRequest::Get {
                key,
                return_contract_code,
                subscribe,
                ..
            } => {
                assert_eq!(key, expected_id);
                assert!(
                    !return_contract_code,
                    "the subscribe GET must not pull the ~800 KB WASM to the client"
                );
                assert!(subscribe, "the subscribe GET must register a subscription");
            }
            other => panic!("expected a Get, got {other:?}"),
        }
    }

    /// freenet/river#757: after a subscribe GET, local state that the network
    /// lacks must be detected (and so pushed as a delta), identical state must
    /// not, and a difference only in the locally rebuilt `actions_state` must
    /// not either: a decoded network state never has one.
    #[test]
    fn local_state_ahead_detects_only_what_an_update_would_carry() {
        use crate::components::app::freenet_api::response_handler::get_response::local_state_ahead;
        let (network, params, owner_sk) = create_test_room();
        let owner = params.owner;

        assert!(!local_state_ahead(&network, &network, &owner));

        let mut offline = network.clone();
        add_message(&mut offline, &owner_sk, "sent while offline");
        assert!(local_state_ahead(&offline, &network, &owner));

        let mut rebuilt = network.clone();
        rebuilt
            .recent_messages
            .actions_state
            .deleted
            .insert(river_core::room_state::message::MessageId(FastHash(7)));
        assert_ne!(rebuilt, network, "fixture: only actions_state differs");
        assert!(!local_state_ahead(&rebuilt, &network, &owner));
    }

    /// Each request the subscribe sweep sends that subscribes (the code-free
    /// GET and the seeding PUT) must arm its own timeout pass and note itself
    /// as requested, after setting `Subscribing`: nothing else runs a pass if
    /// its reply never comes.
    #[test]
    fn every_subscribing_request_of_the_sweep_arms_its_own_pass() {
        let body = process_rooms_source();
        let sent = "subscribe_request_sent_in(sync_info,*owner_vk)";
        assert_eq!(body.matches(sent).count(), 2, "the GET arm and the PUT arm");
        let status = "update_sync_status(owner_vk,RoomSyncStatus::Subscribing);";
        for (name, start) in [
            ("GET", body.find("subscribe_get_request(owner_vk)").unwrap()),
            ("PUT", body.find("SentPutRequestforroom").unwrap()),
        ] {
            let tail = &body[start..];
            let set = tail.find(status).expect("status set after the send");
            let arm = tail.find(sent).expect("request noted");
            assert!(set < arm, "{name}: noted after Subscribing is set");
        }
    }

    /// `process_rooms`' body, comments and whitespace stripped, test module cut.
    fn process_rooms_source() -> String {
        let src = include_str!("room_synchronizer.rs");
        let production = src.split("mod tests {").next().unwrap();
        let stripped: String = crate::util::strip_comments(production)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let start = stripped
            .find("pubasyncfnprocess_rooms(")
            .expect("process_rooms must exist");
        let body = &stripped[start..];
        body[..body
            .find("pub(crate)fnupdate_room_state(")
            .expect("update_room_state follows process_rooms")]
            .to_string()
    }

    /// freenet/river#757 wiring. The GET route must record the GET as this
    /// room's outstanding subscribe BEFORE sending it (the fallback PUT keys
    /// off that flag: without it a NotFound is ignored and a timeout retries
    /// the GET forever), send the code-free GET, and `continue` so it never
    /// also sends the PUT. The PUT route must still build the seed PUT.
    #[test]
    fn process_rooms_routes_get_then_falls_through_to_the_seed_put() {
        let body = process_rooms_source();
        let route = body
            .find("ifroute==SubscribeRoute::Get{")
            .expect("process_rooms must branch on the subscribe route");
        let get_arm = &body[route..];
        let get_arm = &get_arm[..get_arm
            .find("continue;")
            .expect("the GET arm must end in `continue;`")];
        let noted = get_arm
            .find("note_subscribe_get_sent(owner_vk)")
            .expect("the GET arm must mark the subscribe GET outstanding");
        let sent = get_arm
            .find("subscribe_get_request(owner_vk)")
            .expect("the GET arm must send the code-free subscribe GET");
        assert!(noted < sent, "mark it outstanding before the send");
        assert!(
            !get_arm.contains("seed_put_request"),
            "the GET arm must not also PUT"
        );
        let put = body
            .find("seed_put_request(owner_vk,state)")
            .expect("process_rooms must send seed_put_request on the PUT route");
        assert!(
            put > route + get_arm.len(),
            "the seed PUT must be the fallthrough after the GET arm"
        );
    }

    #[test]
    fn an_invitation_get_arms_its_own_timeout_check() {
        // Fresh-profile invite stall: the stuck-invite reset only runs inside
        // `process_rooms`, so sending the invite's GET must schedule the
        // `ProcessRooms` that evaluates it.
        let body = process_rooms_source();
        assert!(
            body.contains(
                "Ok(_)=>{info!(\"SentGetRequestforroom{:?}\",MemberId::from(owner_vk));schedule_invite_timeout_check();}"
            ),
            "a sent invitation GET must arm the invitation timeout check"
        );
        // The invite pass runs through the `PendingInvites` methods the
        // budget tests drive, so those tests cover this code path.
        for call in [
            "PENDING_INVITES.with_mut(|pending|pending.reset_stuck(now_ms()))",
            "PENDING_INVITES.read().awaiting_get()",
        ] {
            assert!(body.contains(call), "process_rooms must call {call}");
        }
        // A refused GET (budget spent) is skipped, and only an accepted one
        // marks the room Subscribing in SYNC_INFO.
        let gate = body
            .find("letSome(retry_count)=PENDING_INVITES.with_mut(|pending|pending.begin_get(&owner_vk,now_ms()))else{")
            .expect("process_rooms must gate the invite GET on begin_get");
        let after = &body[gate..];
        let else_end = after.find("};").expect("the else block ends");
        assert!(
            after[..else_end].contains("continue;"),
            "a refused invite GET must be skipped"
        );
        let register = body
            .find("sync_info.register_new_room(owner_vk);sync_info.update_sync_status(&owner_vk,RoomSyncStatus::Subscribing);")
            .expect("process_rooms registers the invited room");
        assert!(
            gate < register,
            "SYNC_INFO is set only after begin_get accepts"
        );
        let src: String = crate::util::strip_comments(include_str!("room_synchronizer.rs"))
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let helper = &src[src
            .find("fnschedule_invite_timeout_check(){")
            .expect("helper exists")..];
        let helper = &helper[..helper.find("pub(crate)fnsubscribe_get_request(").unwrap()];
        assert!(
            helper.contains("from_millis(INVITATION_TIMEOUT_MS+1000")
                && helper.contains("SynchronizerMessage::ProcessRooms"),
            "the check runs ProcessRooms after INVITATION_TIMEOUT_MS"
        );
    }

    /// freenet/river#769 wiring. A re-keyed room is taken out of the
    /// subscribe sweep (`Subscribing`) and handed to the re-key merge, which
    /// seeds it, BEFORE the sweep runs: otherwise the sweep sends a code-free
    /// GET whose NotFound seeds this device's snapshot alone. A merge still
    /// owed from an earlier load is retried in the background from the sweep.
    #[test]
    fn process_rooms_merges_a_rekeyed_room_before_the_subscribe_sweep() {
        let body = process_rooms_source();
        let subscribing = body
            .find("ifletSome(owed)=owed_merge{SYNC_INFO.with_mut(|sync_info|{sync_info.update_sync_status(owner_vk,RoomSyncStatus::Subscribing);});ifstart_rekey_merge(*owner_vk,owed,room_state,true).await")
            .expect("a re-keyed room is held Subscribing, then merged with seed");
        let sweep = body
            .find("sync_info.rooms_awaiting_subscription()")
            .expect("process_rooms runs the subscribe sweep");
        assert!(
            subscribing < sweep,
            "the re-key merge starts before the sweep"
        );
        assert!(
            body[..subscribing].contains("fresh_rekey_merge(room_data,old_contract_key)"),
            "only a fresh re-key blocks the room on its merge"
        );
        // A room already syncing this session is skipped by the sweep, so its
        // merge must start from here, in the background (#771 review).
        let syncing = body
            .find("ifletSome(owed)=owed_merge.clone().filter(|_|already_syncing){start_rekey_merge(*owner_vk,owed,room_state.clone(),false).await;}")
            .expect("an already-syncing room merges in the background");
        assert!(syncing < subscribing);
        let retry = body
            .find("start_rekey_merge(*owner_vk,owed,state.clone(),false)")
            .expect("an owed merge is retried in the background");
        assert!(
            retry > sweep,
            "the retry rides the sweep, it does not block it"
        );
    }

    /// This file's source with the test module and all whitespace removed.
    ///
    /// Cutting at `mod tests` (not `#[cfg(test)]`) is what keeps these pins
    /// from matching their own assertion literals. Stripping whitespace keeps
    /// them alive across a rustfmt pass that splits a growing call's arguments
    /// over several lines.
    fn production_source_whitespace_stripped() -> String {
        let src = include_str!("room_synchronizer.rs");
        let cut = src
            .find("mod tests {")
            .expect("this file must have a `mod tests {` to cut at");
        src[..cut].chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// A room in `ROOMS`, held as bob, with bob's recorded purge of token 1,
    /// and the network state in which bob's other device's envelope (token 7)
    /// won.
    fn purge_heal_room() -> (VerifyingKey, ChatRoomStateV1) {
        use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        use river_core::room_state::direct_messages::{
            advance_recipient_purges, DirectMessagesDelta, PurgeToken,
        };
        use river_core::room_state::member::{AuthorizedMember, Member};
        let owner_sk = SigningKey::from_bytes(&[61u8; 32]);
        let bob_sk = SigningKey::from_bytes(&[62u8; 32]);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(owner_vk);
        let params = ChatRoomParametersV1 { owner: owner_vk };
        let base = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: owner_id,
                    ..Default::default()
                },
                &owner_sk,
            ),
            members: river_core::room_state::member::MembersV1 {
                members: vec![AuthorizedMember::new(
                    Member {
                        owner_member_id: owner_id,
                        invited_by: owner_id,
                        member_vk: bob_sk.verifying_key(),
                    },
                    &owner_sk,
                )],
            },
            ..Default::default()
        };
        let other_device =
            advance_recipient_purges(&bob_sk, &owner_vk, None, [PurgeToken([7; 16])]).unwrap();
        let mut network = base.clone();
        network
            .apply_delta(
                &base,
                &params,
                &Some(ChatRoomStateV1Delta {
                    direct_messages: Some(DirectMessagesDelta {
                        new_messages: vec![],
                        advanced_purges: vec![other_device],
                    }),
                    ..Default::default()
                }),
            )
            .unwrap();
        let mut rd = crate::room_data::test_minimal_room_data(owner_vk);
        rd.self_sk = Some(bob_sk.clone());
        rd.room_state = base;
        rd.own_purges.record(
            MemberId::from(bob_sk.verifying_key()),
            [PurgeToken([1; 16])],
        );
        ROOMS.with_mut(|rooms| rooms.map.insert(owner_vk, rd));
        (owner_vk, network)
    }

    fn held_tombstones(
        owner_vk: &VerifyingKey,
    ) -> Vec<river_core::room_state::direct_messages::PurgeToken> {
        ROOMS.read().map[owner_vk]
            .room_state
            .direct_messages
            .purges
            .iter()
            .flat_map(|p| p.state.purged.clone())
            .collect()
    }

    /// An incoming full state whose winning purge envelope omits a purge
    /// this device recorded leaves the room holding the re-signed union.
    #[test]
    fn a_full_state_ingestion_re_signs_a_lost_purge() {
        use river_core::room_state::direct_messages::PurgeToken;
        let dom = dioxus::prelude::VirtualDom::new(|| rsx! {});
        dom.in_scope(dioxus::prelude::ScopeId::ROOT, || {
            let (owner_vk, network) = purge_heal_room();
            RoomSynchronizer::update_room_state_inner(owner_vk, network);
            assert_eq!(
                held_tombstones(&owner_vk),
                vec![PurgeToken([1; 16]), PurgeToken([7; 16])]
            );
        });
    }

    /// The same for an incoming delta.
    #[test]
    fn a_delta_ingestion_re_signs_a_lost_purge() {
        use river_core::room_state::direct_messages::PurgeToken;
        let dom = dioxus::prelude::VirtualDom::new(|| rsx! {});
        dom.in_scope(dioxus::prelude::ScopeId::ROOT, || {
            let (owner_vk, network) = purge_heal_room();
            let delta = ChatRoomStateV1Delta {
                direct_messages: Some(
                    river_core::room_state::direct_messages::DirectMessagesDelta {
                        new_messages: vec![],
                        advanced_purges: network.direct_messages.purges.clone(),
                    },
                ),
                ..Default::default()
            };
            RoomSynchronizer::apply_delta_inner(owner_vk, delta);
            assert_eq!(
                held_tombstones(&owner_vk),
                vec![PurgeToken([1; 16]), PurgeToken([7; 16])]
            );
        });
    }

    /// Both inbound-sync paths re-sign a DM purge this device signed that the
    /// winning envelope omits, and mark the room for sync when they do
    /// (behaviour pinned by `a_device_whose_purge_lost_re_signs_the_union`
    /// in `room_data.rs`).
    #[test]
    fn both_ingestion_paths_heal_own_purges() {
        let src = production_source_whitespace_stripped();
        let delta_at = src.find("fnapply_delta_inner(").expect("apply_delta_inner");
        let state_at = src
            .find("fnupdate_room_state_inner(")
            .expect("update_room_state_inner");
        let (first, second) = if delta_at < state_at {
            (&src[delta_at..state_at], &src[state_at..])
        } else {
            (&src[state_at..delta_at], &src[delta_at..])
        };
        for body in [first, second] {
            assert!(body.contains("purges_healed=room_data.heal_own_purges();"));
            assert!(body.contains("ifpurges_healed{crate::components::app::mark_needs_sync("));
        }
    }

    /// Every GET path that brings network state into a held room re-signs a
    /// lost DM purge after the state lands: the re-accept refresh, the join,
    /// the imported-room replacement, the refresh merge and the recovered
    /// state of a backward probe, and the two whose sync is not otherwise
    /// marked mark it. None of the calls sits behind a constant condition.
    #[test]
    fn every_get_ingestion_path_heals_own_purges() {
        let raw = include_str!("response_handler/get_response.rs");
        let cut = raw.find("mod tests {").expect("a tests module to cut at");
        // Comment lines are dropped, so a commented-out call does not count.
        let src: String = raw[..cut]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .flat_map(|l| l.chars())
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(src.matches("room_data.heal_own_purges()").count(), 5);
        assert_eq!(
            src.matches("ifpurges_healed{crate::components::app::mark_needs_sync(owner_vk);}")
                .count(),
            2
        );
        assert!(
            !src.contains("iffalse"),
            "no call behind a constant condition"
        );
    }

    /// Issue freenet/river#526 regression guard.
    ///
    /// The two inbound-sync call sites must use the CUTOFF-GATED unhide.
    /// Their "newly landed" predicate is a diff against local state, which
    /// cannot tell a genuinely new DM from an old one that left local state
    /// (`post_apply_cleanup`'s membership sweep) and was re-offered by a peer
    /// — nor from the empty-pre-merge-snapshot case on the full-state path,
    /// where EVERY DM reads as newly landed. Calling the unconditional
    /// `unhide_dm_thread` from either site destroys the user's archive on
    /// ordinary sync churn, and persists the destruction.
    ///
    /// The unconditional variant is still correct for the explicit-user-action
    /// call sites (Undo toast, Archived-panel Un-archive, outbound send) —
    /// those live in other files, so this pin is scoped to this one.
    #[test]
    fn inbound_sync_paths_never_unhide_unconditionally() {
        let src = production_source_whitespace_stripped();
        assert!(
            !src.contains(&unconditional_unhide_needle()),
            "room_synchronizer must never call the unconditional \
             chat_delegate::unhide_dm_thread — an inbound DM that merely \
             RE-landed after a membership sweep would destroy the pair's \
             archive entry (#526). Use unhide_dm_thread_if_dm_is_newer, which \
             compares the DM's timestamp against the archive cutoff."
        );
        assert_eq!(
            src.matches(&gated_unhide_needle()).count(),
            2,
            "both inbound-sync paths (apply_delta_inner and \
             update_room_state_inner) must route through the gated unhide \
             (#526). A dropped call site silently re-regresses one of them."
        );
    }

    /// The batch fold keeps the LARGEST timestamp per sender, so a merge that
    /// mixes a re-landed old DM with a genuinely new one still revives the
    /// thread (#526).
    #[test]
    fn fold_newly_landed_to_max_ts_keeps_largest_per_sender() {
        let a = MemberId(FastHash(1));
        let b = MemberId(FastHash(2));
        let folded = fold_newly_landed_to_max_ts(vec![(a, 500), (b, 10), (a, 1_500), (a, 900)]);
        assert_eq!(folded.len(), 2, "one entry per sender");
        let a_ts = folded.iter().find(|(s, _)| *s == a).unwrap().1;
        let b_ts = folded.iter().find(|(s, _)| *s == b).unwrap().1;
        assert_eq!(
            a_ts, 1_500,
            "the newest DM in the batch must win — picking an arbitrary member \
             would make revival depend on merge order"
        );
        assert_eq!(b_ts, 10);
    }

    /// Order must not depend on `HashMap` iteration order, so the sequence of
    /// unhide/save calls is deterministic across runs.
    #[test]
    fn fold_newly_landed_to_max_ts_is_deterministically_ordered() {
        // Eight senders, not three: with three keys a HashMap fold would
        // coincidentally match the sorted order on roughly one run in six, so
        // dropping the sort would survive the mutation a meaningful fraction
        // of the time. Eight makes that ~1e-5.
        let ids: Vec<MemberId> = (1..=8).map(|i| MemberId(FastHash(i))).collect();
        let input: Vec<(MemberId, u64)> = ids.iter().map(|id| (*id, 10u64)).collect();
        let mut expected = input.clone();
        expected.sort_by_key(|(s, _)| *s);

        assert_eq!(fold_newly_landed_to_max_ts(input.clone()), expected);
        let mut reversed = input;
        reversed.reverse();
        assert_eq!(fold_newly_landed_to_max_ts(reversed), expected);
    }

    /// An empty batch produces no unhide calls at all.
    #[test]
    fn fold_newly_landed_to_max_ts_empty_is_empty() {
        assert!(fold_newly_landed_to_max_ts(Vec::new()).is_empty());
    }

    /// Codex review finding on PR #286: the delta-path unhide alone
    /// leaves the same bug reachable when DMs arrive via the
    /// full-state merge path (refresh GET after sleep / resubscription
    /// / initial sync). The `update_room_state_inner` path must
    /// apply the same diff-and-unhide logic.
    #[test]
    fn update_room_state_inner_also_revives_hidden_thread_for_inbound_dm() {
        // Find the update_room_state_inner function body and assert
        // the pre-merge snapshot + post-merge collection + unhide
        // call all appear AFTER its declaration. We don't try to
        // parse Rust; instead we split the file at the function
        // signature and look at the suffix.
        //
        // The slice is taken from the TEST-STRIPPED source (#526): the test
        // module sits after this function in the file, so a suffix of the raw
        // source would include these assertions' own literals and the pin
        // would pass no matter what the production code did.
        let src = production_source_whitespace_stripped();
        let marker = "fnupdate_room_state_inner(";
        let split_at = src.find(marker).expect(
            "update_room_state_inner must exist in this file — the test is targeting the wrong path",
        );
        let suffix = &src[split_at..];
        // The same shape as the apply_delta_inner pins, but on the
        // suffix slice so we know they're in this function.
        assert!(
            suffix.contains("pre_merge_dm_sigs"),
            "update_room_state_inner must snapshot pre-merge DM signatures \
             so full-state-path DM arrivals revive a hidden thread (#267)."
        );
        assert!(
            suffix.contains("newly_landed_inbound_senders"),
            "update_room_state_inner must collect newly-landed inbound DM \
             senders post-merge (#267)."
        );
        assert!(
            suffix.contains(&gated_unhide_needle()),
            "update_room_state_inner must route each newly-landed inbound DM \
             through unhide_dm_thread_if_dm_is_newer so the #267 fix covers \
             both the delta path AND the full-state merge path. Without this, \
             a refresh GET that delivers a new inbound DM into a hidden thread \
             leaves the thread archived."
        );
    }

    /// Pin that the incoming-state merge path hands `summarize` the ROOM's
    /// own state, not a cheap `ChatRoomStateV1::default()` sentinel.
    ///
    /// # History
    ///
    /// `update_room_state_inner` used to call
    /// `room_state.merge(&ChatRoomStateV1::default(), &params, &incoming)`,
    /// saving a full-state clone per network event (the freenet/river#246
    /// follow-up). That was sound only while EVERY field's `summarize`/`delta`
    /// declared its `parent_state` argument unused — which the predecessor of
    /// this test asserted.
    ///
    /// It is no longer true. `MessagesV1::summarize` reads
    /// `max_recent_messages` off `parent_state` to size its retention horizon,
    /// the mechanism that stops a peer being offered messages it would
    /// immediately prune. Under the sentinel it reads the DEFAULT cap (100)
    /// instead of the room's, so a room at a smaller cap advertises an OPEN
    /// horizon, and the sender ships a window of messages the room drops on
    /// arrival — on every fan-out, forever. That is the loop the horizon
    /// exists to close.
    ///
    /// # Discrimination design
    ///
    /// The final STATE is identical either way (the extra messages are pruned
    /// straight back out), so asserting on post-merge state cannot catch this
    /// — that is exactly how the regression would slip through. The assertion
    /// is therefore on the DELTA `merge_incoming_state` returns: with the
    /// correct parent it must be empty, with the sentinel it is not. Verified
    /// by mutation: swapping `local.summarize(local, params)` back to
    /// `local.summarize(&ChatRoomStateV1::default(), params)` fails this test.
    #[test]
    fn merge_uses_room_state_as_parent_so_horizon_is_correct() {
        use river_core::room_state::configuration::AuthorizedConfigurationV1;

        let (mut room_state, params, owner_sk) = create_test_room();

        // A cap well below the default of 100, so a sentinel parent reads a
        // materially different value.
        let mut cfg = room_state.configuration.configuration.clone();
        cfg.max_recent_messages = 5;
        room_state.configuration = AuthorizedConfigurationV1::new(cfg, &owner_sk);

        // Explicit timestamps rather than `add_message`'s `SystemTime::now()`:
        // the whole point is a strict older/newer split, and two `now()` calls
        // can land on the same instant, which would make the ordering fall
        // through to the (random) message-id tiebreak and the test flaky.
        let at = |state: &mut ChatRoomStateV1, secs: u64, body: &str| {
            let msg = MessageV1 {
                room_owner: state.configuration.configuration.owner_member_id,
                author: MemberId::from(&owner_sk.verifying_key()),
                content: RoomMessageBody::public(body.to_string()),
                time: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)).into(),
            };
            state
                .recent_messages
                .messages
                .push(AuthorizedMessageV1::new(msg, &owner_sk));
        };

        // The peer's window is strictly older: three messages the room has
        // never seen, every one below anything the room retains.
        let mut incoming = room_state.clone();
        for i in 0..3u64 {
            at(&mut incoming, 1_000 + i, &format!("older-{i}"));
        }
        for i in 0..5u64 {
            at(&mut room_state, 2_000 + i, &format!("newer-{i}"));
        }

        // Premise: the room is at capacity and the peer really does hold
        // messages it lacks, or the assertion below is vacuous.
        assert_eq!(
            room_state.recent_messages.messages.len(),
            5,
            "test premise: the room must be exactly at its cap"
        );
        let held: Vec<_> = room_state
            .recent_messages
            .messages
            .iter()
            .map(|m| m.id())
            .collect();
        assert!(
            incoming
                .recent_messages
                .messages
                .iter()
                .any(|m| !held.contains(&m.id())),
            "test premise: the incoming state must hold messages the room lacks"
        );

        let before = room_state.recent_messages.messages.clone();
        let applied =
            merge_incoming_state(&mut room_state, &params, &incoming).expect("merge must succeed");

        assert!(
            applied
                .as_ref()
                .and_then(|d| d.recent_messages.as_ref())
                .is_none(),
            "the merge pulled over messages the room prunes on arrival —              `summarize` was given the wrong parent_state, so the retention              horizon was computed against the DEFAULT max_recent_messages              instead of this room's. See MessagesV1::RetentionHorizon."
        );
        assert_eq!(
            room_state.recent_messages.messages, before,
            "and, consistently, the retained window must be untouched"
        );
    }

    /// freenet/river#703: the incoming state's configuration outranks the
    /// room's and raises `max_recent_messages` from 5 to 10. The room is at
    /// its old cap with newer messages; the incoming state holds older ones.
    /// The merged room has room for them, so `merge_incoming_state` must pull
    /// them over: its horizon is read against the MERGED configuration
    /// (`summarize_with_merged_configuration`). Read against the room's own
    /// cap, the horizon withholds them and the delta carries no messages.
    #[test]
    fn merge_incoming_state_reads_a_raised_cap_from_the_incoming_configuration() {
        use river_core::room_state::configuration::AuthorizedConfigurationV1;

        let (mut room_state, params, owner_sk) = create_test_room();
        let mut cfg = room_state.configuration.configuration.clone();
        cfg.owner_member_id = params.owner_id();
        cfg.max_recent_messages = 5;
        room_state.configuration = AuthorizedConfigurationV1::new(cfg.clone(), &owner_sk);
        let at = |state: &mut ChatRoomStateV1, secs: u64| {
            let msg = MessageV1 {
                room_owner: params.owner_id(),
                author: params.owner_id(),
                content: RoomMessageBody::public(format!("m{secs}")),
                time: (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)).into(),
            };
            state
                .recent_messages
                .messages
                .push(AuthorizedMessageV1::new(msg, &owner_sk));
        };
        let mut incoming = room_state.clone();
        cfg.configuration_version += 1;
        cfg.max_recent_messages = 10;
        incoming.configuration = AuthorizedConfigurationV1::new(cfg, &owner_sk);
        for i in 0..3u64 {
            at(&mut incoming, 1_000 + i);
        }
        for i in 0..5u64 {
            at(&mut room_state, 2_000 + i);
        }

        let applied =
            merge_incoming_state(&mut room_state, &params, &incoming).expect("merge must succeed");
        assert!(
            applied
                .as_ref()
                .and_then(|d| d.recent_messages.as_ref())
                .is_some_and(|m| m.len() == 3),
            "the merge withheld older messages the raised cap keeps"
        );
        assert_eq!(room_state.recent_messages.messages.len(), 8);
        assert_eq!(
            room_state.configuration.configuration.max_recent_messages,
            10
        );
    }

    /// Pin the OTHER leg: `apply_delta` may still be handed a cheap
    /// `ChatRoomStateV1::default()` sentinel.
    ///
    /// # Why this needs its own test
    ///
    /// `merge_uses_room_state_as_parent_so_horizon_is_correct` above pins the
    /// `summarize` leg. It cannot pin this one: it drives
    /// `merge_incoming_state` on both sides of its assertion, and
    /// `merge_incoming_state` ALWAYS passes the sentinel to `apply_delta`, so
    /// the sentinel becoming unsafe is invisible to it. This test therefore
    /// calls `apply_delta` directly, once with each parent.
    ///
    /// # The invariant, and what breaks if it goes
    ///
    /// The `#[composable]` macro's generated `apply_delta` takes
    /// `_parent_state` and shadows it with a per-field `self.clone()`
    /// (`freenet-scaffold-macro/src/lib.rs`, whose own comment calls this
    /// "ugly" — a description, not a stability promise). Two live call sites
    /// bet on it: `merge_incoming_state` and the `apply_delta_inner` path.
    ///
    /// If a freenet-scaffold bump ever forwarded `_parent_state`, both UI
    /// ingestion paths would apply every delta against a DEFAULT state:
    /// `members` empty, so `MessagesV1::apply_delta`'s author-must-be-a-member
    /// retain drops EVERY message; `bans` empty; `max_members` and
    /// `max_recent_messages` at their defaults rather than the room's. Silent,
    /// total, local message loss — with no error anywhere.
    ///
    /// The room here deliberately carries a non-default `max_members`,
    /// `max_recent_messages` and a real ban, because those are exactly the
    /// `parent_state` fields the per-field `apply_delta`s read.
    #[test]
    fn apply_delta_ignores_its_outer_parent_state_so_the_sentinel_is_safe() {
        use river_core::room_state::ban::{AuthorizedUserBan, BansV1, UserBan};
        use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
        use river_core::room_state::member::{AuthorizedMember, Member, MembersV1};
        use std::time::Duration;

        let owner_sk = SigningKey::generate(&mut rand::thread_rng());
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let params = ChatRoomParametersV1 { owner: owner_vk };

        let member_sks: Vec<SigningKey> = (0..3)
            .map(|_| SigningKey::generate(&mut rand::thread_rng()))
            .collect();
        let authorize = |sk: &SigningKey| {
            AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: sk.verifying_key(),
                },
                &owner_sk,
            )
        };

        // Every one of these is deliberately NOT the default.
        let cfg = Configuration {
            owner_member_id: owner_id,
            max_recent_messages: 4,
            max_members: 3,
            max_message_size: 500,
            max_user_bans: 5,
            ..Default::default()
        };

        let banned_id = MemberId::from(&member_sks[2].verifying_key());
        let ban = AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: (SystemTime::UNIX_EPOCH + Duration::from_secs(9_000)).into(),
                banned_user: banned_id,
            },
            owner_id,
            &owner_sk,
        );

        let msg_at = |sk: &SigningKey, secs: u64, body: &str| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: owner_id,
                    author: MemberId::from(&sk.verifying_key()),
                    content: RoomMessageBody::public(body.to_string()),
                    time: (SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).into(),
                },
                sk,
            )
        };

        let mut local = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(cfg, &owner_sk),
            members: MembersV1 {
                members: vec![authorize(&member_sks[0]), authorize(&member_sks[1])],
            },
            bans: BansV1(vec![ban]),
            ..Default::default()
        };
        for i in 0..3u64 {
            local.recent_messages.messages.push(msg_at(
                &member_sks[0],
                2_000 + i,
                &format!("held-{i}"),
            ));
        }

        // An incoming peer with more members and more messages, so the delta
        // is non-trivial across several fields.
        let mut incoming = local.clone();
        incoming.members.members.push(authorize(&member_sks[2]));
        for i in 0..4u64 {
            incoming.recent_messages.messages.push(msg_at(
                &member_sks[1],
                3_000 + i,
                &format!("new-{i}"),
            ));
        }

        let delta = incoming.delta(&incoming, &params, &local.summarize(&local, &params));
        assert!(
            delta.is_some(),
            "test premise: the incoming state must actually produce a delta"
        );

        // --- the assertion: both parents must give byte-identical results ---
        let mut via_sentinel = local.clone();
        via_sentinel
            .apply_delta(&ChatRoomStateV1::default(), &params, &delta)
            .expect("sentinel-parent apply");

        let mut via_self = local.clone();
        let self_parent = via_self.clone();
        via_self
            .apply_delta(&self_parent, &params, &delta)
            .expect("self-parent apply");

        assert_eq!(
            via_sentinel, via_self,
            "applying the same delta against the sentinel parent and against the \
             room's own state produced DIFFERENT states. The #[composable] macro \
             has stopped ignoring its outer `parent_state`, so `merge_incoming_state` \
             and `apply_delta_inner` are now merging every room against a DEFAULT \
             state — empty members, empty bans, default caps. Fix those call sites \
             to pass the room's own state (a clone) before this ships."
        );

        // --- proof the assertion above is not vacuous ---
        //
        // The two parents are NOT interchangeable to a field that genuinely
        // reads its `parent_state`. `MessagesV1::apply_delta` does, so calling
        // it directly shows the divergence the room WOULD get if the macro
        // forwarded the argument. Without this, the assertion above would still
        // pass if the two parents happened to be equivalent, and would be
        // pinning nothing.
        let msg_delta = delta
            .as_ref()
            .and_then(|d| d.recent_messages.clone())
            .expect("test premise: the delta must carry messages");

        let mut msgs_sentinel = local.recent_messages.clone();
        msgs_sentinel
            .apply_delta(
                &ChatRoomStateV1::default(),
                &params,
                &Some(msg_delta.clone()),
            )
            .expect("messages under sentinel parent");
        let mut msgs_real = local.recent_messages.clone();
        msgs_real
            .apply_delta(&local, &params, &Some(msg_delta))
            .expect("messages under the real parent");

        assert!(
            msgs_sentinel.messages.is_empty(),
            "premise: under a DEFAULT parent the members list is empty, so the \
             author-must-be-a-member retain must drop every message — that is \
             the silent data loss this pin exists to prevent"
        );
        assert_ne!(
            msgs_sentinel.messages, msgs_real.messages,
            "the two parents must be distinguishable to a field that reads \
             parent_state, or the equality assertion above pins nothing"
        );
    }

    /// A network delta refused at a late field changes nothing: the ban it also
    /// carries, applied before that field, does not stay.
    #[test]
    fn a_refused_network_delta_leaves_the_room_unchanged() {
        use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
        use river_core::room_state::direct_messages::{
            AuthorizedRecipientPurges, DirectMessagesDelta, RecipientPurges,
        };
        let owner_sk = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };
        let owner_id = MemberId::from(&params.owner);
        let ban = AuthorizedUserBan::new(
            UserBan {
                owner_member_id: owner_id,
                banned_at: std::time::SystemTime::UNIX_EPOCH.into(),
                banned_user: MemberId::from(
                    &ed25519_dalek::SigningKey::from_bytes(&[8u8; 32]).verifying_key(),
                ),
            },
            owner_id,
            &owner_sk,
        );
        let refused = AuthorizedRecipientPurges {
            recipient_id: owner_id,
            state: RecipientPurges {
                version: 0,
                purged: vec![],
            },
            recipient_signature: ban.signature,
        };
        let with_purges = |advanced_purges| ChatRoomStateV1Delta {
            bans: Some(vec![ban.clone()]),
            direct_messages: Some(DirectMessagesDelta {
                new_messages: vec![],
                advanced_purges,
            }),
            ..Default::default()
        };
        let before = ChatRoomStateV1::default();
        let mut local = before.clone();
        apply_incoming_delta(&mut local, &params, with_purges(vec![refused]))
            .expect_err("version 0 is reserved");
        assert_eq!(local, before);

        apply_incoming_delta(&mut local, &params, with_purges(vec![])).unwrap();
        assert_eq!(local.bans.0, vec![ban], "premise: the ban is a good one");
    }

    /// A locally-retained message must reach the wire even when its timestamp
    /// sorts at or below the BASELINE's oldest-retained key.
    ///
    /// # The bug this pins
    ///
    /// `compute_update_data` used `baseline.summarize(baseline, params)`
    /// directly. `baseline` is `last_synced_state` — this device's own
    /// snapshot, NOT a receiver — so the retention horizon inside it filtered
    /// the device's outgoing update against a STALE view of its own retention
    /// window. Anything sorting at or below that horizon was dropped from the
    /// delta and never put on the wire; `compute_update_data` then returned
    /// `None`, which in `process_rooms` still calls
    /// `sync_info.state_updated(..)` and advances the baseline, so it was never
    /// retried either.
    ///
    /// # Reachability — narrower than first described, and worth stating
    ///
    /// An earlier version of this comment (and of the commit that introduced
    /// the fix) claimed a clock-skewed device would simply never send anything.
    /// **That is wrong and is corrected here.** The UI send path applies the
    /// composed message through `room_data.room_state.apply_delta` before any
    /// sync tick (`conversation.rs`), and `MessagesV1::apply_delta` sorts by
    /// `(time, id)` and drains from the FRONT — so on a device already AT
    /// capacity, a message sorting below the local window is dropped LOCALLY at
    /// compose time and never reaches `compute_update_data` at all.
    ///
    /// The reachable trigger needs `current` to be BELOW cap while `baseline`
    /// was AT cap publishing a real horizon. Two routes:
    ///
    /// * `max_recent_messages` is RAISED, so back-filled older messages are
    ///   retained locally but still sort below the stale horizon. Modelled
    ///   here.
    /// * `post_apply_cleanup`'s ban/member sweep shrinks the local set while
    ///   `last_synced_state` still holds the pre-sweep snapshot.
    ///
    /// This test models the first route rather than an unreachable state: the
    /// baseline is at its cap of 3 and publishes a real `OldestRetained`, and
    /// `current` has the cap raised to 10 and holds a back-filled older message
    /// below that horizon. The configuration bump rides along in the delta,
    /// which is why the whole-delta assertion expects two fields.
    #[test]
    fn outbound_update_is_not_filtered_by_the_senders_own_horizon() {
        use river_core::room_state::configuration::AuthorizedConfigurationV1;
        use std::time::Duration;

        let (mut room_state, params, owner_sk) = create_test_room();
        add_members_and_bans(&mut room_state, &owner_sk);

        let msg_at = |secs: u64, body: &str| {
            AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: room_state.configuration.configuration.owner_member_id,
                    author: MemberId::from(&owner_sk.verifying_key()),
                    content: RoomMessageBody::public(body.to_string()),
                    time: (SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).into(),
                },
                &owner_sk,
            )
        };

        // BASELINE: cap 3, exactly 3 messages, so it publishes a real horizon.
        let mut baseline = room_state.clone();
        let mut cfg = baseline.configuration.configuration.clone();
        cfg.owner_member_id = MemberId::from(&owner_sk.verifying_key());
        cfg.max_recent_messages = 3;
        baseline.configuration = AuthorizedConfigurationV1::new(cfg.clone(), &owner_sk);
        for i in 0..3u64 {
            baseline
                .recent_messages
                .messages
                .push(msg_at(5_000 + i, &format!("synced-{i}")));
        }
        assert!(
            matches!(
                baseline
                    .recent_messages
                    .retention_horizon(baseline.configuration.configuration.max_recent_messages),
                river_core::room_state::message::RetentionHorizon::OldestRetained(_)
            ),
            "test premise: the baseline must be at capacity and publish a real horizon"
        );

        // CURRENT: the room raised its cap, so a back-filled older message is
        // now retained locally even though it sorts below the stale horizon.
        let mut current = baseline.clone();
        let mut raised = cfg;
        raised.max_recent_messages = 10;
        raised.configuration_version += 1;
        current.configuration = AuthorizedConfigurationV1::new(raised, &owner_sk);
        let backfilled = msg_at(1_000, "back-filled-below-the-stale-horizon");
        let newer_a = msg_at(9_001, "newer-a");
        let newer_b = msg_at(9_002, "newer-b");
        current.recent_messages.messages.push(backfilled.clone());
        current.recent_messages.messages.push(newer_a.clone());
        current.recent_messages.messages.push(newer_b.clone());

        // Premise: `current` is genuinely BELOW its cap, so this state is
        // reachable through `apply_delta` — the earlier version of this test
        // held 6 messages against a cap of 3, which `apply_delta` can never
        // produce.
        assert!(
            current.recent_messages.messages.len()
                <= current.configuration.configuration.max_recent_messages,
            "test premise: `current` must be below its own cap, or the state is unreachable"
        );

        let update = compute_update_data(&current, Some(&baseline), &params)
            .unwrap()
            .expect("a locally-retained message must produce an outgoing update");

        let bytes = match update {
            UpdateData::Delta(d) => d.into_bytes(),
            other => panic!("expected a delta, got {other:?}"),
        };
        let delta: ChatRoomStateV1Delta =
            ciborium::de::from_reader(bytes.as_slice()).expect("decode outgoing delta");

        let mut sent: Vec<_> = delta
            .recent_messages
            .as_ref()
            .map(|m: &Vec<AuthorizedMessageV1>| m.iter().map(|m| m.id()).collect())
            .unwrap_or_default();
        sent.sort();
        assert!(
            sent.contains(&backfilled.id()),
            "the locally-RETAINED message was filtered out of the OUTGOING update by \
             this device's OWN stale horizon. `compute_update_data` would then return \
             None, and the `None` branch in process_rooms advances the baseline, so it \
             is never retried. See `outbound_summary`."
        );

        // The other direction, which is how this fix would go wrong:
        // neutralising the horizon must NOT widen the update into a resend of
        // everything already synced. Exact set equality, not a count.
        let mut expected = vec![backfilled.id(), newer_a.id(), newer_b.id()];
        expected.sort();
        assert_eq!(
            sent, expected,
            "the outgoing update must be EXACTLY the messages the baseline lacks. \
             Anything more means clearing the horizon has widened it into a resend \
             of already-synced state; anything less means something is still \
             filtering the send path."
        );

        // ...and exactly the fields that genuinely differ: the messages, plus
        // the configuration bump that raised the cap. Any OTHER populated field
        // means `outbound_summary` over-cleared something and every sync tick
        // now re-sends it.
        assert_eq!(
            populated_delta_fields(&delta),
            vec!["configuration", "recent_messages"],
            "the outgoing update touched fields the baseline already has"
        );
    }

    /// The THIRD horizon — `DirectMessagesSummary::global_horizon`, added by
    /// freenet/river#519's whole-set DM cap.
    ///
    /// This one is a regression test for a miss, not a hypothetical. The
    /// top-level `EXHAUSTIVE DESTRUCTURE` in `outbound_summary` only binds
    /// `ChatRoomStateV1Summary`'s own fields, so a horizon added one level down
    /// inside `DirectMessagesSummary` compiled clean and was silently fed to
    /// `delta` on the SEND path — reintroducing, on a new field, the exact bug
    /// the guard was written to prevent.
    ///
    /// Its blast radius is larger than the pair horizon's: `pair_horizons` needs
    /// `MAX_DM_MESSAGES_PER_PAIR` (100) DMs in ONE ordered pair before it
    /// publishes anything, whereas the global horizon fires once the room holds
    /// `max_direct_messages` DMs in total across every pair — and the default is
    /// 300 against a live official room already holding 499. So the filter would
    /// have been active on every sync tick there, permanently.
    ///
    /// Every pair here stays far below its own cap, so `pair_horizons` is empty
    /// and only the global horizon can do the filtering.
    #[test]
    fn outbound_update_is_not_filtered_by_the_senders_own_dm_global_horizon() {
        use river_core::room_state::configuration::AuthorizedConfigurationV1;
        use river_core::room_state::direct_messages::sign_direct_message;

        let (mut room_state, params, owner_sk) = create_test_room();
        add_members_and_bans(&mut room_state, &owner_sk);

        let recipient_id = MemberId::from(&owner_sk.verifying_key());
        let sender_sks: Vec<SigningKey> = (0..3)
            .map(|_| SigningKey::generate(&mut rand::thread_rng()))
            .collect();
        let dm_from = |sk: &SigningKey, ts: u64, tag: u8| {
            sign_direct_message(
                sk,
                MemberId::from(&sk.verifying_key()),
                recipient_id,
                &params.owner,
                ts,
                vec![tag; 8],
            )
            .expect("sign dm")
        };

        // Six DMs across THREE ordered pairs — two each, so no pair is near its
        // own cap — against a global cap of six. The baseline is therefore at
        // the GLOBAL cap and nowhere near any pair cap.
        let mut capped = room_state.configuration.configuration.clone();
        capped.max_direct_messages = Some(6);
        capped.configuration_version += 1;
        room_state.configuration = AuthorizedConfigurationV1::new(capped, &owner_sk);
        for (i, sk) in sender_sks.iter().enumerate() {
            room_state
                .direct_messages
                .messages
                .push(dm_from(sk, 5_000 + i as u64, 1));
            room_state
                .direct_messages
                .messages
                .push(dm_from(sk, 6_000 + i as u64, 2));
        }

        let baseline = room_state.clone();
        let baseline_summary = baseline.direct_messages.summarize(&baseline, &params);
        assert!(
            baseline_summary.pair_horizons.is_empty(),
            "test premise: no pair may be at its own cap, or `pair_horizons` would be \
             doing this test's work instead of `global_horizon`"
        );
        assert!(
            matches!(
                baseline_summary.global_horizon,
                DmRetentionHorizon::OldestRetained(_)
            ),
            "test premise: the baseline must be AT the global cap so a horizon is published"
        );

        // Raise the cap, then back-fill a DM older than the baseline's oldest —
        // reachable in practice by a clock-skewed device, or by re-learning an
        // older DM from a peer after the cap was raised. `current` stays below
        // its own cap, so this state is reachable through `apply_delta`.
        let mut current = baseline.clone();
        let mut raised = current.configuration.configuration.clone();
        raised.max_direct_messages = Some(20);
        raised.configuration_version += 1;
        current.configuration = AuthorizedConfigurationV1::new(raised, &owner_sk);
        let backfilled = dm_from(&sender_sks[0], 1_000, 3);
        let newer = dm_from(&sender_sks[0], 9_001, 4);
        current.direct_messages.messages.push(backfilled.clone());
        current.direct_messages.messages.push(newer.clone());
        assert!(
            current.direct_messages.messages.len()
                <= current
                    .configuration
                    .configuration
                    .effective_max_direct_messages(),
            "test premise: `current` must be below its own cap, or the state is unreachable"
        );

        let update = compute_update_data(&current, Some(&baseline), &params)
            .unwrap()
            .expect("a locally-retained DM must produce an outgoing update");
        let bytes = match update {
            UpdateData::Delta(d) => d.into_bytes(),
            other => panic!("expected a delta, got {other:?}"),
        };
        let delta: ChatRoomStateV1Delta =
            ciborium::de::from_reader(bytes.as_slice()).expect("decode outgoing delta");

        let sent_dms = delta
            .direct_messages
            .as_ref()
            .map(|d| d.new_messages.clone())
            .unwrap_or_default();
        assert!(
            sent_dms
                .iter()
                .any(|m| m.sender_signature == backfilled.sender_signature),
            "the locally-retained DM was filtered out of the OUTGOING update by this \
             device's OWN global horizon. `global_horizon` is receiver-published, \
             exactly like `pair_horizons` and the messages horizon, so it must be \
             neutralised in `outbound_summary` — otherwise `compute_update_data` \
             returns None, `process_rooms` advances the baseline anyway, and the DM is \
             never retried."
        );
        // The other direction: neutralising the horizon must not widen the
        // update into a resend of everything already synced.
        let mut sent_sigs: Vec<_> = sent_dms.iter().map(|m| m.sender_signature).collect();
        sent_sigs.sort_by_key(|s| s.to_bytes());
        let mut expected = vec![backfilled.sender_signature, newer.sender_signature];
        expected.sort_by_key(|s| s.to_bytes());
        assert_eq!(
            sent_sigs, expected,
            "the outgoing update must be EXACTLY the DMs the baseline lacks"
        );
    }

    /// The DM half of the same fix — `pair_horizons.clear()` in
    /// `outbound_summary`.
    ///
    /// This needs its own test because the messages-side test above asserts
    /// only on `delta.recent_messages`. Deleting the single line
    /// `summary.direct_messages.pair_horizons.clear()` leaves that test, and
    /// every other test in the repo, green — while a clock-skewed device's DM
    /// to an at-capacity pair is silently dropped before the wire. That is the
    /// exact failure class the messages side was just fixed for, one line away.
    ///
    /// `DmPairHorizon` is published per ordered `(sender, recipient)` pair that
    /// has reached `MAX_DM_MESSAGES_PER_PAIR`, so it is a receiver-published
    /// quantity for precisely the same reason and must not survive onto the
    /// outbound path either.
    #[test]
    fn outbound_update_is_not_filtered_by_the_senders_own_dm_pair_horizon() {
        use river_core::room_state::direct_messages::{
            sign_direct_message, MAX_DM_MESSAGES_PER_PAIR,
        };

        let (mut room_state, params, owner_sk) = create_test_room();
        add_members_and_bans(&mut room_state, &owner_sk);

        let sender_sk = SigningKey::generate(&mut rand::thread_rng());
        let sender_id = MemberId::from(&sender_sk.verifying_key());
        let recipient_id = MemberId::from(&owner_sk.verifying_key());

        let dm_at = |ts: u64, tag: u8| {
            sign_direct_message(
                &sender_sk,
                sender_id,
                recipient_id,
                &params.owner,
                ts,
                vec![tag; 8],
            )
            .expect("sign dm")
        };

        // Fill the ordered pair to capacity so the baseline publishes a real
        // `DmPairHorizon`. Without this the property is vacuous — a pair below
        // the cap publishes no entry and nothing could be filtered.
        for i in 0..MAX_DM_MESSAGES_PER_PAIR {
            room_state
                .direct_messages
                .messages
                .push(dm_at(5_000 + i as u64, 1));
        }
        let baseline = room_state.clone();
        assert_eq!(
            baseline.direct_messages.pair_horizons().len(),
            1,
            "test premise: the pair must be AT capacity so a horizon is published"
        );

        // DMs this device just composed. `skewed`'s clock-derived timestamp
        // lands below everything the baseline's pair retains; the other is an
        // ordinary newer one, so the assertion below is a real set comparison.
        let skewed = dm_at(1_000, 2);
        let newer = dm_at(9_001, 3);
        let mut current = room_state.clone();
        current.direct_messages.messages.push(skewed.clone());
        current.direct_messages.messages.push(newer.clone());

        let update = compute_update_data(&current, Some(&baseline), &params)
            .unwrap()
            .expect("a newly composed DM must produce an outgoing update");
        let bytes = match update {
            UpdateData::Delta(d) => d.into_bytes(),
            other => panic!("expected a delta, got {other:?}"),
        };
        let delta: ChatRoomStateV1Delta =
            ciborium::de::from_reader(bytes.as_slice()).expect("decode outgoing delta");

        let sent_dms = delta
            .direct_messages
            .as_ref()
            .map(|d| d.new_messages.clone())
            .unwrap_or_default();
        assert!(
            sent_dms
                .iter()
                .any(|m| m.sender_signature == skewed.sender_signature),
            "the locally-composed DM was filtered out of the OUTGOING update by this \
             device's OWN pair horizon. `pair_horizons` is receiver-published, exactly \
             like the messages horizon, so it must be cleared in `outbound_summary` — \
             otherwise a clock-skewed device silently never delivers a DM to any pair \
             it holds at capacity."
        );
        // Exact set equality, for the same reason as the messages test: this is
        // the direction the fix would go wrong in. `outbound_summary` clears
        // only `pair_horizons` and keeps `message_signatures`, so the
        // signature-set difference still bounds the payload.
        let mut sent_sigs: Vec<_> = sent_dms.iter().map(|m| m.sender_signature).collect();
        sent_sigs.sort_by_key(|s| s.to_bytes());
        let mut expected = vec![skewed.sender_signature, newer.sender_signature];
        expected.sort_by_key(|s| s.to_bytes());
        assert_eq!(
            sent_sigs, expected,
            "the outgoing update must be EXACTLY the DMs the baseline lacks — not the \
             whole at-capacity pair, which is what clearing the pair horizon would \
             widen it to if the signature-set difference stopped applying."
        );

        assert_eq!(
            populated_delta_fields(&delta),
            vec!["direct_messages"],
            "the outgoing update touched fields the baseline already has"
        );
    }
}
