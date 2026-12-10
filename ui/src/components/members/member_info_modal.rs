mod ban_button;
mod deputy_button;
mod invited_by_field;
mod nickname_field;

use crate::components::app::{CURRENT_ROOM, MEMBER_INFO_MODAL, ROOMS};
use crate::components::direct_messages::{open_dm_thread, open_invite_via_dm_picker};
use crate::components::icons::{
    line_icon, CROWN_ICON_PATH, JOIN_ICON_PATH, KEY_ICON_PATH, SHIELD_ICON_PATH,
};
use crate::components::members::member_info_modal::ban_button::{BanButton, BanConfirmationModal};
use crate::components::members::member_info_modal::deputy_button::DeputyButton;
use crate::components::members::member_info_modal::invited_by_field::InvitedByField;
use crate::components::members::member_info_modal::nickname_field::NicknameField;
use crate::components::members::{ban_gate, BanGate};
use crate::util::display_name::display_nickname;
use dioxus::logger::tracing::*;
use dioxus::prelude::*;
use river_core::room_state::member::MemberId;
use river_core::room_state::ChatRoomParametersV1;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

/// Move keyboard focus to the MemberInfoModal backdrop so Escape remains
/// wired after opening, switching members via `InvitedByField`, or blurring
/// `NicknameField` on Enter.
pub(super) fn focus_member_info_backdrop() {
    #[cfg(target_arch = "wasm32")]
    {
        if !crate::modal_a11y::is_dialog_id_topmost("member-info-backdrop") {
            return;
        }
        if let Some(el) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("member-info-backdrop"))
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
        {
            let opts = web_sys::FocusOptions::new();
            opts.set_prevent_scroll(true);
            let _ = el.focus_with_options(&opts);
        }
    }
}

/// The viewer's own [`MemberId`] in this room, or `None` when this build holds
/// no local identity for it (see `RoomData::self_member_id`).
///
/// A newtype rather than a bare `Option<MemberId>` so that the `member_id ==
/// self_member_id` sites below keep reading as the question they actually ask —
/// "is this the viewer?" — and answer `false` for every member when there is no
/// identity to compare against. Sites that genuinely need the id (the ban gate,
/// the deputy helpers) match on the inner `Option` and degrade explicitly, so
/// the two halves of the identity question cannot be conflated.
#[derive(Clone, Copy, PartialEq)]
struct SelfMemberId(Option<MemberId>);

impl PartialEq<SelfMemberId> for MemberId {
    fn eq(&self, other: &SelfMemberId) -> bool {
        other.0 == Some(*self)
    }
}

impl PartialEq<MemberId> for SelfMemberId {
    fn eq(&self, other: &MemberId) -> bool {
        self.0 == Some(*other)
    }
}

/// Shape shared by every member-info chip: outlined and quiet, a muted line
/// icon then the label, as the member panel draws the same markers.
const TAG_CHIP_CLASS: &str =
    "inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full border border-border-hover text-[13px] font-medium";

/// A member-info chip's icon, in the muted colour.
fn chip_icon(path: &'static str) -> Element {
    rsx! {
        span { class: "inline-flex text-text-muted", {line_icon(path, 14)} }
    }
}

#[component]
pub fn MemberInfoModal() -> Element {
    // Memos
    // Both memos below read ROOMS fallibly, and this modal is mounted for the
    // whole app session (app.rs renders it unconditionally), so a contended pass
    // that dropped their ROOMS subscription would strand them for good. The
    // anchor keeps a dependency the nudge can wake. See
    // `crate::util::signal_guard` and freenet/river#555.
    // Read CURRENT_ROOM (infallible) BEFORE the fallible ROOMS read in both memos
    // below. That ordering is load-bearing on its own -- it leaves a backup
    // subscription if the anchor/nudge channel is ever broken -- and the anchor
    // then covers the case the ordering cannot: a contended pass still drops the
    // ROOMS subscription, so without a nudge the memo waits for an unrelated
    // CURRENT_ROOM change. See `crate::util::signal_guard` and freenet/river#555.
    let current_room_data_signal = use_memo(move || {
        crate::util::signal_guard::anchor();
        let key = CURRENT_ROOM.read().owner_key?;
        let Ok(rooms) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return None;
        };
        rooms.map.get(&key).cloned()
    });
    let self_member_id: Memo<Option<MemberId>> = use_memo(move || {
        // This was the worse of the two before the fix: `ROOMS.try_read().ok()?`
        // came FIRST, so a contended pass returned before CURRENT_ROOM was read
        // and left the memo with ZERO subscriptions, in a modal that never
        // unmounts.
        crate::util::signal_guard::anchor();
        let key = CURRENT_ROOM.read().owner_key?;
        let Ok(rooms) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return None;
        };
        rooms.map.get(&key).and_then(|r| r.self_member_id())
    });

    // Memoized values
    let owner_key_signal = use_memo(move || CURRENT_ROOM.read().owner_key);

    // Track which member (if any) has Confirm Ban open so the confirmation
    // dialog renders as a sibling outside `#member-info-backdrop` instead of
    // nesting `role="dialog" aria-modal="true"`.
    let mut confirm_ban_member: Signal<Option<MemberId>> = use_signal(|| None);

    // Every hook stays above the early `current_room_data` return below so
    // hook count and order never change between renders.
    let on_close_member_info = use_callback(move |_| {
        crate::util::defer(move || {
            MEMBER_INFO_MODAL.with_mut(|signal| {
                signal.member = None;
            });
        });
    });

    // Move focus to the modal backdrop after DOM flush whenever the displayed
    // member opens or switches (e.g. via `InvitedByField`), so Escape always
    // dismisses the modal instead of stranding focus on `document.body`.
    use_effect(move || {
        let current = MEMBER_INFO_MODAL.read().member;
        if *confirm_ban_member.peek() != current {
            confirm_ban_member.set(None);
        }
        if current.is_some() {
            focus_member_info_backdrop();
        }
    });

    // Event handlers
    let handle_close_modal = {
        move |_| {
            crate::util::defer(move || {
                MEMBER_INFO_MODAL.with_mut(|signal| {
                    signal.member = None;
                });
            });
        }
    };

    // Room state - create a longer-lived binding
    let current_room_data = current_room_data_signal.read();
    let room_state = match current_room_data.as_ref() {
        Some(state) => state,
        None => {
            return rsx! { div { "Room state not available" } };
        }
    };

    // Resolve `self_member_id` once at the top so the later
    // `self_member_id` sites are panic-safe under a
    // concurrent ROOMS-write race (Skeptical M2 on PR #260). The
    // pre-existing code unwraps in three places; this single
    // resolution covers all of them.
    //
    // This used to early-return an EMPTY element when the id was unknown, which
    // blanked the whole modal — and became newly reachable once the member list
    // stopped blanking, so a reader could click a rendered row and get nothing.
    // Everything the modal says about the TARGET is public room state that needs
    // no local identity: the nickname, the member id, the invite chain, the 🛡
    // appointer names, and the ⚠ impersonation sentence — which this is the ONLY
    // surface to render as visible TEXT, and therefore the only explanation a
    // touch user can reach at all (`title=` never fires on touch).
    //
    // Only the statements ABOUT THE VIEWER depend on the id — is-this-me, the
    // "invited by you" / "invited you" tags, Ban, Deputize, and the
    // viewer-relative 🛡 — and each degrades to its "not me" / unavailable
    // answer below, the same way the member-list row does.
    let self_member_id = SelfMemberId(self_member_id());

    // Count rooms other than the current one — used to gate the
    // "Share invite" button so it doesn't lead to an empty picker
    // (Skeptical L1 on PR #260).
    // `None` when ROOMS could not be read: the button stays disabled, but the
    // "join or create another room" hint is only true for a successful read of 0.
    let other_rooms_count: Option<usize> = ROOMS.try_read().ok().map(|r| {
        let current = CURRENT_ROOM.read().owner_key;
        r.map.keys().filter(|k| Some(**k) != current).count()
    });

    // Extract member info and members list
    let member_info_v1 = &room_state.room_state.member_info;
    let members_list = &room_state.room_state.members.members;

    let modal_content = if let Some(member_id) = MEMBER_INFO_MODAL.read().member {
        // Find the CANONICAL AuthorizedMemberInfo for the given member_id
        // (highest member_info_rank: version, then signature digest) — not a
        // bare first-match. `verify` accepts duplicate member_info records
        // per member_id (migration safety), so a first-match `.find()` can
        // read a losing (e.g. revoked) record (freenet/river#411 round 8).
        let member_info = match member_info_v1.canonical(member_id) {
            Some(mi) => mi,
            None => {
                error!("Member info not found for member {member_id}");
                return rsx! {
                    div {
                        class: "p-4 bg-error-bg border-l-[3px] border-danger rounded-lg text-text",
                        "Member information is missing or corrupted"
                    }
                };
            }
        };

        // Try to find the AuthorizedMember for the given member_id
        let member = members_list.iter().find(|m| m.member.id() == member_id);

        // Determine if the member is the room owner
        let is_owner = owner_key_signal
            .as_ref()
            .is_some_and(|k| MemberId::from(&*k) == member_id);

        // Only show error if member isn't found AND isn't the owner
        if member.is_none() && !is_owner {
            error!("Member {member_id} not found in members list and is not owner");
            return rsx! {
                div {
                    class: "p-4 bg-error-bg border-l-[3px] border-danger rounded-lg text-text",
                    "Member not found in room members list"
                }
            };
        }

        // Determine if the member is downstream of the current user in the invite chain
        let is_downstream = member
            .and_then(|m| {
                owner_key_signal.as_ref().map(|owner| {
                    let params = ChatRoomParametersV1 { owner: *owner };
                    // Get the invite chain for this member
                    let invite_chain = room_state.room_state.members.get_invite_chain(m, &params);

                    // `self_member_id` (a `SelfMemberId`, resolved at
                    // modal-top) is captured by this closure. With no known
                    // identity BOTH comparisons below are false, so the
                    // "🔑 Invited by You" tag simply does not show — the
                    // relationship is unknowable, not false-able.
                    // Member is downstream if:
                    // 1. Current user is owner (owner can ban anyone), or
                    // 2. Current user appears in their invite chain (upstream of target)
                    invite_chain.is_ok_and(|chain| {
                        self_member_id == CURRENT_ROOM.read().owner_id().unwrap()
                            || chain.iter().any(|m| m.member.id() == self_member_id)
                    })
                })
            })
            .unwrap_or(false);

        // Ban authority (#410 / #411 round 4 D / #478). The Ban button is gated on
        // REAL ban authority — owner / invite-ancestor / deputy — via
        // `is_ban_authorized`, NOT bare downstream ancestry (`is_downstream`), so a
        // deputy sees Ban for members in their deputizer's subtree. `is_downstream`
        // is still used above for the "🔑 Invited by You" relationship tag, which
        // is a different meaning and must not change.
        //
        // `ban_gate` folds in the "you may not ban yourself out of the room" rule
        // and distinguishes its two negative answers, so the ONE case where the
        // action is taken away from someone who would otherwise have had it —
        // banning yourself, or banning an ancestor whose cascade sweeps you up —
        // gets a visible explanation instead of a mysteriously absent button.
        //
        // With no known identity there is no viewer for the rule to be about,
        // so it degrades to `NoAuthority` — the same answer an unrelated member
        // gets. That hides Ban (rather than offering an action whose ban
        // envelope could not be signed) and leaves `ban_refusal` `None`, which
        // is correct: nothing was taken away from anyone.
        let gate = owner_key_signal
            .as_ref()
            .zip(self_member_id.0)
            .map(|(owner, me)| {
                ban_gate(
                    &room_state.room_state.members,
                    &room_state.room_state.member_info,
                    me,
                    member_id,
                    MemberId::from(&*owner),
                    room_state
                        .room_state
                        .configuration
                        .configuration
                        .max_members,
                )
            })
            .unwrap_or(BanGate::NoAuthority);
        let can_ban = gate == BanGate::Allowed;
        let ban_refusal = match gate {
            BanGate::WouldRemoveViewer(reason) | BanGate::IssuerTooDeep(reason) => Some(reason),
            BanGate::Allowed | BanGate::NoAuthority => None,
        };

        info!(
            "Rendering MemberInfoModal for member_id: {:?} is_owner: {:?} is_downstream: {:?} can_ban: {:?}",
            member_id, is_owner, is_downstream, can_ban
        );

        // Member-ID tags for names that collide (freenet/river#1213): the
        // inviter's and the appointers' names below carry them, as they do
        // everywhere else. The target's own tag is shown by `NicknameField`.
        let name_tags = owner_key_signal
            .as_ref()
            .map(|owner| {
                crate::util::name_collision::name_tags_for_room(
                    &room_state.room_state,
                    &owner,
                    &room_state.secrets,
                )
            })
            .unwrap_or_default();

        // Get the inviter's nickname and ID
        let (invited_by, inviter_id) = match (member, is_owner) {
            (_, true) => ("N/A (Room Owner)".to_string(), None),
            (Some(m), false) => {
                let inviter_id = m.member.invited_by;
                let nickname = member_info_v1
                    .canonical(inviter_id)
                    .map(|mi| {
                        display_nickname(&mi.member_info.preferred_nickname, &room_state.secrets)
                    })
                    .unwrap_or_else(|| "Unknown".to_string());
                let nickname =
                    crate::util::name_collision::tagged(&nickname, name_tags.get(inviter_id));
                (nickname, Some(inviter_id))
            }
            _ => ("Unknown".to_string(), None),
        };

        // Deputy authority gating (#410). Unlike Ban (gated on the TARGET being
        // downstream), Deputize is gated on the VIEWER holding authority: the
        // owner, or a member whose own invite subtree is non-empty. The deputy
        // can be any member, so this shows in any member's modal (except self /
        // owner as targets); it is hidden entirely for a viewer with an empty
        // subtree to avoid advertising power they don't have.
        //
        // No code change was needed for the unknown-identity case: both branches
        // compare a member id against `self_member_id`, which matches nobody when
        // there is no identity, so this lands on `false` — the same "hide the
        // action" answer a viewer with an empty subtree gets. Deputizing signs a
        // `member_info` record, so an offered button would fail anyway.
        let viewer_has_authority = {
            let viewer_is_owner = owner_key_signal
                .as_ref()
                .is_some_and(|k| MemberId::from(&*k) == self_member_id);
            if viewer_is_owner {
                true
            } else if let Some(owner) = owner_key_signal.as_ref() {
                let params = ChatRoomParametersV1 { owner: *owner };
                room_state.room_state.members.members.iter().any(|m| {
                    m.member.id() != self_member_id
                        && room_state
                            .room_state
                            .members
                            .get_invite_chain(m, &params)
                            .map(|chain| chain.iter().any(|a| a.member.id() == self_member_id))
                            .unwrap_or(false)
                })
            } else {
                false
            }
        };
        // Whether the target is currently one of the VIEWER's own deputies.
        // Unanswerable without a local identity, so it degrades to `false`
        // (moot in practice — `viewer_has_authority` is also false there, which
        // hides the button entirely).
        let target_is_my_deputy = self_member_id.0.is_some_and(|me| {
            room_state
                .room_state
                .member_info
                .deputies_of(me)
                .contains(&member_id)
        });

        // The 🛡 legend chip below (freenet/river#451). Computed with the SAME
        // shared helper the member-list row and the conversation's author line
        // use, so the modal shows the shield under exactly the same condition,
        // and with the same tooltip, as they do. `None` means no shield here.
        //
        // Single-target variant: this component is not memoised, and the sweep
        // decrypts every deputy's appointer nicknames.
        //
        // The shield is viewer-RELATIVE ("this member could ban me"), so with no
        // known identity there is nobody for it to be relative to and it degrades
        // to no shield — the same choice the member-list row makes. Standing in
        // an arbitrary viewer id would assert a relevance that is not this
        // reader's. The appointer names below hang off this, so they go with it.
        let deputy_badge: Option<super::DeputyBadge> = owner_key_signal
            .as_ref()
            .zip(self_member_id.0)
            .and_then(|(owner, me)| {
                super::deputy_badge_for_viewer(
                    &room_state.room_state.members,
                    &room_state.room_state.member_info,
                    &room_state.secrets,
                    MemberId::from(&*owner),
                    me,
                    member_id,
                )
            });
        let deputy_tooltip = deputy_badge
            .as_ref()
            .map(super::DeputyBadge::tooltip)
            .unwrap_or_default();
        // Decrypted display nickname for the target (for the deputy action copy).
        let target_nickname = display_nickname(
            &member_info.member_info.preferred_nickname,
            &room_state.secrets,
        );
        // The same with its member-ID tag when the name collides (#1213), for
        // the deputy and ban copy, so two members sharing a name are told apart.
        let target_shown =
            crate::util::name_collision::tagged(&target_nickname, name_tags.get(member_id));

        // The ⚠ impersonation warning (freenet/river#489), through the SAME
        // entry point the member-list row and the conversation's author line
        // use, so this surface cannot show a badge the others do not — the
        // cross-surface drift #451 fixed for the shield.
        //
        // Fed `target_nickname`, which is the text this modal actually renders.
        // Checking the raw sealed nickname would compare a string nobody sees.
        //
        // ## Why this pays for the whole badge map
        //
        // `impersonation_checker_for_viewer` takes the badge map, so this builds
        // the map `deputy_badge_for_viewer` above deliberately avoids: in a
        // private room that is an ECIES unseal per appointer. It is worth it
        // here, because the alternative is not "a cheaper warning" but "no
        // explanation at all on a phone". A `title=` tooltip NEVER FIRES ON
        // TOUCH, so on mobile the ⚠ beside a name is a bare glyph, and the
        // reader's natural next move — tapping the name, which opens THIS modal
        // — used to explain nothing. This modal is opened by a deliberate click
        // and renders one member; it is not a per-keystroke path.
        //
        // The shield above still uses the single-target helper: it is pinned by
        // `modal_renders_deputy_shield_via_shared_helper` and by two Playwright
        // specs, and re-deriving it from this map would put that behaviour on a
        // different code path for no gain.
        let impersonation = owner_key_signal.as_ref().and_then(|owner| {
            let owner_id = MemberId::from(&*owner);
            // Same viewer-relative degradation as the single-target shield
            // above. Losing the map does NOT lose the warning: the protected
            // set is "the owner, plus every member badged in this viewer's
            // view", so it falls back to the owner alone — and someone imitating
            // the room owner is exactly the case that needs no local identity to
            // judge. That matters here more than anywhere: this modal is the
            // only surface that spells the warning out as visible text.
            let deputy_badges = match self_member_id.0 {
                Some(me) => super::deputy_badges_for_viewer(
                    &room_state.room_state.members,
                    &room_state.room_state.member_info,
                    &room_state.secrets,
                    owner_id,
                    me,
                ),
                None => std::collections::HashMap::new(),
            };
            let checker = super::impersonation_checker_for_viewer(
                &room_state.room_state.member_info,
                &room_state.secrets,
                owner_id,
                &deputy_badges,
            );
            // BOTH ids below are `member_id`, the member whose modal this is —
            // never `self_member_id`. The 4th argument never suppresses the
            // badge; it picks which of the two true sentences the tooltip
            // states (see `ImpersonationWarning`), so passing the VIEWER's
            // privilege there would tell a moderator looking at an impostor
            // "Name conflict … Both are real", exonerating the impostor to
            // exactly the people who would act on it. The argument list is
            // kept contiguous, with no comment inside it, so the pin in
            // `modal_passes_the_target_id_and_the_targets_own_privilege` can
            // match it whitespace-insensitively.
            super::impersonation_warning_for_display(
                &checker,
                member_id,
                &target_nickname,
                super::privilege_in_view(member_id, owner_id, &deputy_badges),
            )
        });
        let impersonation_tooltip = impersonation
            .as_ref()
            .map(crate::util::confusable::ImpersonationWarning::tooltip)
            .unwrap_or_default();
        // The chip's label is the tooltip's OWN leading clause (everything
        // before the first colon: "Impersonation warning" or "Name conflict").
        // Deriving it means this surface cannot invent wording that drifts from
        // the single definition in `ImpersonationWarning::tooltip`, and it
        // follows the tooltip's privileged/unprivileged branch for free. Safe to
        // split on: `tooltip_contains_no_nickname_content` pins that no nickname
        // reaches this string, so the colon is always ours.
        let impersonation_label = impersonation_tooltip
            .split(':')
            .next()
            .unwrap_or_default()
            .to_string();

        // The avatar's hue under this viewer's salt for the room (a fallible
        // read: contended, the disc is neutral and the nudge re-renders).
        let avatar_hue = owner_key_signal().and_then(|owner_vk| {
            crate::avatar_salt::ensure_avatar_salt(owner_vk.to_bytes());
            // A dependency the nudge can wake (#555).
            crate::util::signal_guard::anchor();
            let salt = crate::avatar_salt::salt_for_render(&owner_vk.to_bytes())?;
            let vk = if is_owner {
                owner_vk
            } else {
                member?.member.member_vk
            };
            Some(crate::components::conversation::avatar::display_hue(
                &salt,
                vk.as_bytes(),
            ))
        });

        // Get the member ID string to display
        let member_id_str = member_id.to_string();

        // The member's full ed25519 verifying key (base58) — the collision-proof
        // identity, matching what riverctl's `member list` / `identity whoami`
        // print as `verifying_key`. The short "Member ID" above is only a 40-bit
        // truncation two members can share; this key names exactly one member,
        // so it is what to compare when you must be sure who a member is. For the
        // owner it's the room key; otherwise the member's own key.
        let verifying_key_str = if is_owner {
            owner_key_signal().map(|vk| bs58::encode(vk.as_bytes()).into_string())
        } else {
            member.map(|m| bs58::encode(m.member.member_vk.as_bytes()).into_string())
        };

        rsx! {
            // Modal backdrop
            div {
                id: "member-info-backdrop",
                "data-testid": "member-info-backdrop",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "member-info-modal-title",
                class: "fixed inset-0 z-50 flex items-center justify-center",
                tabindex: "-1",
                // Also focus on mount/remount in case ROOMS was transiently
                // contended when MEMBER_INFO_MODAL transitioned to Some(_).
                onmounted: move |_| focus_member_info_backdrop(),
                crate::modal_a11y::DialogA11yGuard {
                    dialog_id: "member-info-backdrop".to_string(),
                    on_close: Some(on_close_member_info),
                }
                // Overlay
                div {
                    class: "absolute inset-0 bg-black/50",
                    onclick: handle_close_modal
                }
                // Modal content
                div {
                    "data-testid": "member-info-modal",
                    class: "relative z-10 w-full max-w-md mx-4 bg-panel rounded-xl shadow-xl border border-border",
                    div {
                        class: "p-6",
                        // The member's avatar beside the title, by the
                        // conversation's colouring rule. Decorative.
                        div { class: "flex items-center gap-3 mb-4",
                            div {
                                "aria-hidden": "true",
                                "data-testid": "member-info-avatar",
                                class: format!(
                                    "msg-avatar{}{}",
                                    if avatar_hue.is_some() { " msg-avatar-hued" } else { "" },
                                    if member_id == self_member_id { " msg-avatar-self" } else { "" },
                                ),
                                style: crate::components::conversation::avatar::avatar_style(avatar_hue),
                                {crate::components::conversation::avatar::initials(&target_nickname)}
                            }
                            h1 {
                                id: "member-info-modal-title",
                                class: "text-[16px] font-semibold text-text",
                                "Member Info"
                            }
                        }

                        // Show tags for owner, self, and relationships
                        div {
                            "data-testid": "member-info-tags",
                            class: "flex flex-wrap gap-2 mb-4",
                            if is_owner {
                                span {
                                    "data-testid": "member-info-owner-tag",
                                    class: "{TAG_CHIP_CLASS} text-text",
                                    {chip_icon(CROWN_ICON_PATH)}
                                    "Room Owner"
                                }
                            }
                            if member_id == self_member_id {
                                span {
                                    "data-testid": "member-info-self-tag",
                                    class: "{TAG_CHIP_CLASS} text-text",
                                    "You"
                                }
                            }
                            if is_downstream {
                                span {
                                    "data-testid": "member-info-invited-by-you-tag",
                                    class: "{TAG_CHIP_CLASS} text-text",
                                    {chip_icon(KEY_ICON_PATH)}
                                    "Invited by You"
                                }
                            }
                            // Check if this member invited the current user
                            if let Some(self_member) = members_list.iter().find(|m| m.member.id() == self_member_id) {
                                if self_member.member.invited_by == member_id {
                                    span {
                                        "data-testid": "member-info-invited-you-tag",
                                        class: "{TAG_CHIP_CLASS} text-text",
                                        {chip_icon(JOIN_ICON_PATH)}
                                        "Invited You"
                                    }
                                }
                            }
                            // Deputy shield — mirrors the member-list 🛡 badge
                            // (freenet/river#451). Shown under the same
                            // viewer-relevant condition as the row, with the
                            // same tooltip. The tooltip counts the appointers
                            // rather than naming them; the names themselves are
                            // listed below.
                            if deputy_badge.is_some() {
                                span {
                                    "data-testid": "member-info-deputy-tag",
                                    role: "img",
                                    class: "{TAG_CHIP_CLASS} text-text",
                                    title: "{deputy_tooltip}",
                                    "aria-label": "{deputy_tooltip}",
                                    {chip_icon(SHIELD_ICON_PATH)}
                                    "Deputy"
                                }
                            }
                            // The ⚠ impersonation warning (#489). Deliberately
                            // NOT mutually exclusive with the 🛡 above: two
                            // deputies whose names collide each carry a real
                            // shield AND a real warning, and suppressing the
                            // warning for a badged member would hand a
                            // deputised sockpuppet exactly the immunity the
                            // per-name exemption exists to deny. The tooltip,
                            // not the badge, is what changes in that case.
                            if impersonation.is_some() {
                                span {
                                    "data-testid": "member-info-impersonation-tag",
                                    role: "img",
                                    // Amber, not `text-text`: the colour is the warning.
                                    class: "{TAG_CHIP_CLASS} border-[color-mix(in_srgb,var(--color-warning-text)_45%,transparent)] text-warning-text",
                                    title: "{impersonation_tooltip}",
                                    "aria-label": "{impersonation_tooltip}",
                                    "{crate::util::confusable::WARNING_GLYPH} {impersonation_label}"
                                }
                            }
                        }

                        // The warning, SPELLED OUT. This is the reason the modal
                        // was wired up at all: `title=` never fires on touch, so
                        // on a phone every other surface can only show the bare
                        // ⚠ glyph. Rendering the same sentence as visible text
                        // makes this the one place a phone user can find out
                        // what the badge means.
                        //
                        // The imitated NAME is shown here and nowhere else, as
                        // its own element. That is safe for the same reason
                        // `appointer_names` is: a nickname is attacker-chosen
                        // and a comma inside it (`Bob, the room owner, Carol`)
                        // forges structure in a flat string, but cannot span two
                        // DOM nodes. Do NOT join it into the sentence above, and
                        // do NOT move it into the tooltip — see
                        // `ImpersonationWarning::tooltip`.
                        if let Some(warning) = impersonation.as_ref() {
                            div {
                                "data-testid": "member-info-impersonation-explanation",
                                class: "mb-4 p-3 rounded-lg bg-warning-bg border-l-[3px] border-warning text-sm text-text",
                                p { class: "mb-1", "{impersonation_tooltip}" }
                                div {
                                    span { class: "mr-1 text-text-muted", "Resembles:" }
                                    // `max-w-full break-words`: this is an
                                    // attacker-chosen nickname, so it can be
                                    // long and contain no spaces at all.
                                    // Without them it overflows the modal's
                                    // `max-w-md` at 320px and pushes the panel
                                    // wider than the viewport.
                                    span {
                                        "data-testid": "member-info-impersonated-name",
                                        class: "inline-block max-w-full break-words px-2 py-0.5 rounded bg-surface border border-border text-text",
                                        "{warning.impersonated.display_name}"
                                    }
                                }
                            }
                        }

                        // The appointers, by name. This is the ONE surface that
                        // shows them, and it renders each as its own element on
                        // purpose: a `title=` attribute is a flat string, so a
                        // nickname of `Bob, the room owner, Carol` inside one
                        // reads as three appointers including a role label
                        // River never granted. One node per appointer makes the
                        // boundaries real rather than punctuation, so a comma
                        // inside a name cannot span two of them.
                        //
                        // Do NOT collapse this into a joined string, and do NOT
                        // move these names into the tooltip above. See
                        // `DeputyBadge::appointer_phrase`.
                        if let Some(badge) = deputy_badge.as_ref() {
                            div {
                                "data-testid": "member-info-deputy-appointers",
                                class: "mb-4 text-[13px] text-text-muted",
                                span { class: "mr-1", "Deputized by:" }
                                for name in badge.appointer_names(&name_tags) {
                                    span {
                                        class: "inline-block px-2 py-0.5 mr-1 mb-1 rounded bg-surface border border-border text-text",
                                        "{name}"
                                    }
                                }
                            }
                        }

                        // Keyed single-item loop: Dioxus 0.7 only remounts a component on
                        // key change inside an iterated fragment, ensuring local signals
                        // (temp_nickname) reset when switching members via InvitedByField.
                        for member_key in [member_id.0 .0] {
                            NicknameField {
                                key: "{member_key}",
                                member_info: member_info.clone(),
                            }
                        }

                        div {
                            class: "mb-4",
                            label {
                                r#for: "member-info-id-input",
                                class: "block text-sm font-medium text-text-muted mb-2",
                                "Member ID"
                            }
                            input {
                                id: "member-info-id-input",
                                "data-testid": "member-info-id-input",
                                class: "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text font-mono text-sm",
                                value: "{member_id_str}",
                                readonly: true
                            }
                        }

                        // The full verifying key — the collision-proof identity.
                        // Shown as its own read-only field so it can be copied
                        // into an allow-list; the short Member ID above is a
                        // 40-bit truncation and should not be trusted for that.
                        if let Some(vk_str) = verifying_key_str.as_ref() {
                            div {
                                class: "mb-4",
                                label {
                                    r#for: "member-info-verifying-key-input",
                                    class: "block text-sm font-medium text-text-muted mb-2",
                                    "Verifying key"
                                }
                                input {
                                    id: "member-info-verifying-key-input",
                                    "data-testid": "member-info-verifying-key-input",
                                    class: "w-full px-3 py-2 bg-surface border border-border rounded-xl text-text font-mono text-sm",
                                    value: "{vk_str}",
                                    readonly: true
                                }
                            }
                        }

                        // Member-action buttons — skip for self (no self-DMs).
                        // Side-by-side flex row, equal-weight styling, short
                        // labels: neither action is "primary" over the
                        // other so giving one an accent colour and the
                        // other surface (as we had) reads as arbitrary.
                        // Both now use the surface style with a hover
                        // accent border. Ban remains separate below
                        // because it's destructive — different styling
                        // is intentional there.
                        //
                        // With no known identity nobody matches, so this row
                        // shows for every member including the viewer's own —
                        // the "not me" degradation. Offering a DM the user
                        // cannot send is the milder failure: the thread itself
                        // now says why (see `dm_thread_modal`), whereas
                        // suppressing the row would hide a working action from
                        // everyone else in the same state.
                        if member_id != self_member_id {
                            {
                                let dm_room = owner_key_signal.unwrap();
                                let share_button_enabled = other_rooms_count.unwrap_or(0) > 0;
                                rsx! {
                                    div { class: "mb-4 flex gap-2",
                                        button {
                                            "data-testid": "member-info-dm-button",
                                            class: "flex-1 px-3 py-1.5 bg-surface hover:bg-surface-hover text-text text-[15px] font-medium rounded-lg transition-colors border border-border",
                                            "aria-label": "Send direct message",
                                            onclick: move |_| {
                                                // Open DM thread BEFORE closing MemberInfoModal so
                                                // DialogA11yGuard transfers the member-row opener onto
                                                // DmThreadModal instead of dropping focus to body.
                                                open_dm_thread(dm_room, member_id);
                                                crate::util::defer(move || {
                                                    MEMBER_INFO_MODAL.with_mut(|signal| {
                                                        signal.member = None;
                                                    });
                                                });
                                            },
                                            "DM"
                                        }
                                        button {
                                            "data-testid": "member-info-share-invite-button",
                                            class: format!(
                                                "flex-1 px-3 py-1.5 text-sm font-medium rounded-lg transition-colors border border-border {}",
                                                if share_button_enabled {
                                                    "bg-surface hover:bg-surface-hover text-text"
                                                } else {
                                                    "bg-surface text-text-muted opacity-60 cursor-not-allowed"
                                                }
                                            ),
                                            disabled: !share_button_enabled,
                                            // `None` means the room list could not be read
                                            // just now; do not claim there are no other rooms.
                                            "aria-label": match other_rooms_count {
                                                Some(n) if n > 0 => "Share an invite to one of your other rooms via direct message",
                                                Some(_) => "Share invite is disabled — you are not a member of any other rooms",
                                                None => "Share invite is unavailable right now",
                                            },
                                            title: match other_rooms_count {
                                                Some(n) if n > 0 => "Generate an invite to one of your other rooms and drop it in a DM here",
                                                Some(_) => "You aren't a member of any other rooms yet",
                                                None => "Share invite is unavailable right now",
                                            },
                                            onclick: move |_| {
                                                if share_button_enabled {
                                                    open_invite_via_dm_picker(dm_room, member_id);
                                                }
                                            },
                                            "Share invite"
                                        }
                                    }
                                    if other_rooms_count == Some(0) {
                                        p {
                                            "data-testid": "member-info-share-invite-hint",
                                            class: "-mt-2 mb-4 text-xs text-text-muted",
                                            "Share invite sends an invite to one of your other rooms. Join or create another room to use it."
                                        }
                                    }
                                }
                            }
                        }

                        if !is_owner {
                            InvitedByField {
                                invited_by: invited_by.clone(),
                                inviter_id: inviter_id,
                            }

                            // Ban + Deputize sit in one row (Ban on the left,
                            // Deputize on the right), matching the DM /
                            // Share-invite button row above.
                            // BOTH actions are gated on the target not being
                            // yourself. Ban used to sit OUTSIDE this guard, so a
                            // deputy opening their own profile saw an enabled
                            // "Ban User" — and the resulting self-ban is
                            // contract-VALID and cascades to their whole invite
                            // subtree (freenet/river#478).
                            if member_id != self_member_id {
                                // #478, transitive case: the Ban action is ALSO
                                // withheld when the cascade would sweep the
                                // viewer up — i.e. the target is one of the
                                // viewer's own invite ancestors. Same damage as
                                // a self-ban, different route, so it is the same
                                // rule (`ban_gate`), not a second special case.
                                // `ban_refusal` is `Some` only when the viewer
                                // would OTHERWISE have had the action, which is
                                // why it also carries the text: a moderator
                                // whose Ban button vanished is owed a reason.
                                //
                                // Rendered as its own full-width block, NOT as a
                                // flex sibling inside the button row below: it
                                // is a sentence-length explanation, not a
                                // button-sized label, and squeezing it into the
                                // row alongside Deputize wrapped and clipped it.
                                if let Some(reason) = ban_refusal {
                                    div {
                                        "data-testid": "ban-withheld-reason",
                                        class: "mt-4 px-3 py-2 text-[13px] text-text-muted bg-surface border border-border rounded-lg",
                                        "{reason}"
                                    }
                                }

                                div { class: "mt-4 flex items-start gap-3",
                                    if ban_refusal.is_none() {
                                        for member_key in [member_id.0 .0] {
                                            BanButton {
                                                key: "{member_key}",
                                                member_to_ban: member_id,
                                                can_ban: can_ban,
                                                confirm_ban_member,
                                            }
                                        }
                                    }

                                    // Deputize / revoke-deputy (#410). Any non-owner
                                    // member (except self) may be deputized; the action
                                    // hides itself when the viewer lacks authority.
                                    for member_key in [member_id.0 .0] {
                                        DeputyButton {
                                            key: "{member_key}",
                                            target: member_id,
                                            viewer_has_authority: viewer_has_authority,
                                            target_is_my_deputy: target_is_my_deputy,
                                            nickname: target_shown.clone(),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Close button
                    button {
                        r#type: "button",
                        "data-testid": "member-info-close-button",
                        class: "absolute top-3 right-3 p-1 text-text-muted hover:text-text transition-colors",
                        title: "Close dialog",
                        "aria-label": "Close dialog",
                        onclick: handle_close_modal,
                        span { "aria-hidden": "true", "✕" }
                    }
                }
            }
            if member_id != self_member_id
                && ban_refusal.is_none()
                && can_ban
                && confirm_ban_member.read().as_ref() == Some(&member_id)
            {
                BanConfirmationModal {
                    member_to_ban: member_id,
                    // The DECRYPTED, sanitised name with its tag, the same
                    // value `DeputyButton` gets.
                    nickname: target_shown.clone(),
                    confirm_ban_member,
                }
            }
        }
    } else {
        rsx! {}
    };

    modal_content
}

#[cfg(test)]
mod ban_gate_tests {
    use crate::components::members::{ban_gate, BanGate};
    use ed25519_dalek::SigningKey;
    use rand::rngs::OsRng;
    use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersV1};
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};

    fn member(
        sk: &SigningKey,
        inviter_id: MemberId,
        inviter_sk: &SigningKey,
        owner_id: MemberId,
    ) -> AuthorizedMember {
        AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: inviter_id,
                member_vk: sk.verifying_key(),
            },
            inviter_sk,
        )
    }

    fn info(sk: &SigningKey, deputies: Vec<MemberId>) -> AuthorizedMemberInfo {
        let id: MemberId = sk.verifying_key().into();
        let mut mi = MemberInfo::new_public(id, 0, "n".to_string());
        mi.deputies = deputies;
        AuthorizedMemberInfo::new_with_member_key(mi, sk)
    }

    /// A member with authority over the target, but deeper in the invite tree
    /// than the room counts bans from, is not offered Ban: the contract drops
    /// a ban by an issuer deeper than the ban evidence depth cap
    /// (`min(max_members, 4)`), so the gate explains instead of signing one.
    #[test]
    fn a_ban_from_deeper_than_the_depth_cap_is_refused_with_a_reason() {
        let owner = SigningKey::generate(&mut OsRng);
        let owner_id: MemberId = owner.verifying_key().into();
        let chain: Vec<SigningKey> = (0..6).map(|_| SigningKey::generate(&mut OsRng)).collect();
        let mut members = Vec::new();
        let (mut inviter_id, mut inviter_sk) = (owner_id, &owner);
        for sk in &chain {
            members.push(member(sk, inviter_id, inviter_sk, owner_id));
            inviter_id = sk.verifying_key().into();
            inviter_sk = sk;
        }
        let members = MembersV1 { members };
        let member_info = MemberInfoV1 {
            member_info: vec![],
        };
        let id = |i: usize| -> MemberId { chain[i].verifying_key().into() };
        let target = id(5); // six invites down
                            // Four invites down: within the cap.
        assert_eq!(
            ban_gate(&members, &member_info, id(3), target, owner_id, 200),
            BanGate::Allowed
        );
        // Five invites down: deeper than the cap.
        assert!(matches!(
            ban_gate(&members, &member_info, id(4), target, owner_id, 200),
            BanGate::IssuerTooDeep(_)
        ));
        // A member limit below 4 lowers the cap with it.
        assert!(matches!(
            ban_gate(&members, &member_info, id(3), target, owner_id, 3),
            BanGate::IssuerTooDeep(_)
        ));
        // The owner is never too deep.
        assert_eq!(
            ban_gate(&members, &member_info, owner_id, target, owner_id, 1),
            BanGate::Allowed
        );
    }

    /// #411 round 4 D: the Ban-button gate uses `is_ban_authorized`, so a deputy
    /// sees Ban for a target in their deputizer's subtree — which the old bare
    /// downstream-ancestry gate (`is_downstream`) would have hidden.
    #[test]
    fn deputy_can_ban_but_unrelated_cannot() {
        let owner = SigningKey::generate(&mut OsRng);
        let d = SigningKey::generate(&mut OsRng); // owner's global-mod deputy
        let u = SigningKey::generate(&mut OsRng); // unrelated member
        let v = SigningKey::generate(&mut OsRng); // target (owner's invitee)
        let owner_id: MemberId = owner.verifying_key().into();
        let d_id: MemberId = d.verifying_key().into();
        let u_id: MemberId = u.verifying_key().into();
        let v_id: MemberId = v.verifying_key().into();

        let members = MembersV1 {
            members: vec![
                member(&d, owner_id, &owner, owner_id),
                member(&u, owner_id, &owner, owner_id),
                member(&v, owner_id, &owner, owner_id),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                info(&owner, vec![d_id]), // owner deputizes D (global mod)
                info(&d, vec![]),
                info(&u, vec![]),
                info(&v, vec![]),
            ],
        };

        // Owner can ban anyone.
        assert_eq!(
            ban_gate(&members, &member_info, owner_id, v_id, owner_id, 200),
            BanGate::Allowed
        );
        // D (owner's deputy) can ban V even though D is NOT an ancestor of V, so
        // the old `is_downstream` gate would have hidden the Ban button.
        assert_eq!(
            ban_gate(&members, &member_info, d_id, v_id, owner_id, 200),
            BanGate::Allowed
        );
        // An unrelated member cannot ban V.
        assert_eq!(
            ban_gate(&members, &member_info, u_id, v_id, owner_id, 200),
            BanGate::NoAuthority
        );
        // Nobody can ban the owner.
        assert_eq!(
            ban_gate(&members, &member_info, d_id, owner_id, owner_id, 200),
            BanGate::NoAuthority
        );
    }

    /// Source-grep pin for freenet/river#451: the modal's icon legend must
    /// render the 🛡 deputy chip, driven by the SAME shared helper the
    /// member-list row and the conversation's author line use. The reported bug
    /// was that the row showed the shield but this modal did not; without this
    /// pin a future refactor could silently drop the chip again, or reintroduce
    /// a private, drifting copy of the viewer-relevance logic.
    ///
    /// The pin now covers the TOOLTIP as well as visibility: all three surfaces
    /// must go through `DeputyBadge::tooltip`, so the shield cannot say
    /// "appointed by X — can ban you" in the conversation and something else
    /// here.
    #[test]
    fn modal_renders_deputy_shield_via_shared_helper() {
        let source = include_str!("member_info_modal.rs");
        let prod = &source[..source
            .find("#[cfg(test)]")
            .expect("member_info_modal.rs should have a #[cfg(test)] block")];

        let chip = prod
            .split_once("\"data-testid\": \"member-info-deputy-tag\"")
            .expect("the member-info modal must render the deputy legend chip (#451)")
            .1;
        let chip = &chip[..chip
            .find("\"Deputy\"")
            .expect("the deputy chip keeps its label")];
        assert!(
            chip.contains("SHIELD_ICON_PATH"),
            "the deputy chip must carry the shield, as the member list's does (#451)"
        );
        assert!(
            prod.contains("deputy_badge_for_viewer"),
            "the deputy chip's visibility must come from the shared \
             `deputy_badge_for_viewer` helper so it cannot drift from the \
             member-list row or the conversation author line (#451)"
        );
        assert!(
            prod.contains("DeputyBadge::tooltip"),
            "the deputy chip's tooltip must come from `DeputyBadge::tooltip` \
             so the wording cannot drift between surfaces (#451)"
        );
    }

    /// This modal is the only surface that shows appointer NAMES, and it must
    /// render each as its own element.
    ///
    /// The tooltip deliberately names nobody, because a `title=` attribute is a
    /// flat string in which a nickname of `Bob, the room owner, Carol` reads as
    /// three appointers including a role label River never granted. Joining
    /// these names — here or anywhere — rebuilds that exact hole with different
    /// punctuation, so the shape is pinned rather than left to a comment.
    #[test]
    fn modal_lists_appointer_names_as_separate_elements() {
        let source = include_str!("member_info_modal.rs");
        let prod = &source[..source
            .find("#[cfg(test)]")
            .expect("member_info_modal.rs should have a #[cfg(test)] block")];

        assert!(
            prod.contains("for name in badge.appointer_names(&name_tags)"),
            "the appointer names must be iterated into one element each; a \
             single interpolated string reintroduces the role-label forgery"
        );
        for joiner in [
            "appointer_names().join",
            "appointer_names().concat",
            "appointer_names(&name_tags).join",
            "appointer_names(&name_tags).concat",
            "deputized_by.join",
        ] {
            assert!(
                !prod.contains(joiner),
                "`{joiner}` flattens attacker-controlled nicknames into one \
                 string, which is the forgery this shape exists to prevent"
            );
        }
    }

    /// freenet/river#489: this modal must render the ⚠ warning, and must render
    /// its sentence as VISIBLE TEXT.
    ///
    /// The visible-text half is the entire reason the modal was wired up, and a
    /// future refactor that "tidied" the explanation into the `title=` alone
    /// would silently undo it while still looking correct on a desktop. A
    /// `title=` tooltip NEVER FIRES ON TOUCH, so on a phone every other surface
    /// can show only a bare glyph, and the reader's natural next move — tapping
    /// the name, which opens this modal — has to be what explains it.
    #[test]
    fn modal_renders_the_impersonation_warning_as_visible_text() {
        let source = include_str!("member_info_modal.rs");
        let prod = &source[..source
            .find("#[cfg(test)]")
            .expect("member_info_modal.rs should have a #[cfg(test)] block")];

        assert!(
            prod.contains("impersonation_warning_for_display"),
            "the ⚠ must come from the shared `impersonation_warning_for_display` \
             entry point, which carries the tier decision — a surface that \
             called the checker directly would render a badge the member list \
             and the conversation do not (#451's cross-surface drift)"
        );
        for bypass in ["check_identical(", "ImpersonationChecker::check"] {
            assert!(
                !prod.contains(bypass),
                "`{bypass}` skips the tier decision in \
                 `impersonation_warning_for_display`"
            );
        }

        // Scoped between anchors rather than by a byte count: the first version
        // took a fixed 900-character window, and adding a comment inside the
        // block silently pushed the element it checks out of range. A pin whose
        // reach depends on how much prose sits above it is not a pin.
        let explanation = {
            let start = prod
                .find("member-info-impersonation-explanation")
                .expect("the modal must render an explanation block for the ⚠");
            let end = prod[start..]
                .find("NicknameField")
                .expect("the explanation block is followed by the nickname field")
                + start;
            &prod[start..end]
        };
        assert!(
            explanation.contains("{impersonation_tooltip}"),
            "the warning's SENTENCE must be rendered as visible text, not only \
             as a `title=` attribute: `title=` does not fire on touch, so a \
             phone user would get a bare glyph and no way to find out what it \
             means"
        );
        assert!(
            explanation.contains("member-info-impersonated-name"),
            "the imitated name must be its own element, so a comma inside an \
             attacker-chosen nickname cannot forge structure the way it did in \
             #488's tooltip"
        );

        // The name must never be folded INTO the sentence — the same rule
        // `ImpersonationWarning::tooltip` states and `appointer_names` follows.
        for joiner in [
            "impersonated.display_name.join",
            "{impersonation_tooltip} {warning.impersonated.display_name}",
        ] {
            assert!(
                !prod.contains(joiner),
                "`{joiner}` joins an attacker-chosen nickname into our sentence"
            );
        }
    }

    /// **The ARGUMENTS, not just the call.** The member list and the
    /// conversation author line each pin theirs; this is the third surface and
    /// was pinned by nothing.
    ///
    /// Two swaps compile, pass every other test in this file, and are invisible
    /// in the example-data fixture — where the impostor and the viewer both
    /// have `privilege_in_view` of `None`, so nothing observable changes:
    ///
    /// * `member_id` -> `self_member_id` at the 2nd argument puts the ⚠ on the
    ///   genuine owner and every genuine moderator.
    /// * `member_id` -> `self_member_id` INSIDE `privilege_in_view` at the 4th
    ///   is the subtler one and matters most in the room this feature exists
    ///   for. A viewer who is themselves badged — every moderator in Freenet
    ///   Official — would open an impostor's modal and be shown the
    ///   PRIVILEGED-clash sentence: "Name conflict … Both are real; check the
    ///   member ID". That is the wording for a legitimate collision, displayed
    ///   for a genuine impersonation, exonerating the impostor to precisely the
    ///   people who would otherwise ban them.
    ///
    /// Whitespace-insensitive so `cargo fmt` may rewrap the call, but still
    /// failing if an ARGUMENT changes.
    #[test]
    fn modal_passes_the_target_id_and_the_targets_own_privilege() {
        let source = include_str!("member_info_modal.rs");
        let prod = &source[..source
            .find("#[cfg(test)]")
            .expect("member_info_modal.rs should have a #[cfg(test)] block")];

        // Scope to the one computation, not the whole file: this file also
        // contains the comment describing the call, and a whole-file scrape
        // would match that instead.
        let start = prod
            .find("let impersonation = owner_key_signal")
            .expect("the modal must compute an impersonation warning");
        let end = prod[start..]
            .find("let impersonation_tooltip")
            .expect("the warning computation is followed by its tooltip")
            + start;
        let call = &prod[start..end];

        let squashed = call.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            squashed.contains(
                "impersonation_warning_for_display( &checker, member_id, &target_nickname, \
                 super::privilege_in_view(member_id, owner_id, &deputy_badges), )"
            ),
            "the member-info modal no longer passes `member_id` — the member \
             whose modal this is — as BOTH the flagged id and the subject of \
             `privilege_in_view`. Passing `self_member_id` at the 2nd argument \
             brands the genuine owner and every genuine moderator; passing it \
             at the 4th shows a badged viewer the \"Name conflict … Both are \
             real\" sentence for a real impostor. Neither is visible in the \
             example-data fixture, which is why this pin exists.\ngot: {squashed}"
        );
    }
}
