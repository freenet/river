use crate::components::app::freenet_api::error_report::ErrorReport;
use crate::components::app::freenet_api::freenet_synchronizer::SynchronizerStatus;
use crate::components::app::{
    CURRENT_ROOM, LAST_CONNECTION_ERROR, MEMBER_INFO_MODAL, ROOMS, SYNC_STATUS,
};
use crate::components::back_to_chat::BackToChatButton;
use crate::components::connection_activity::use_background_reason;
use crate::components::icons::*;
use crate::components::loading_dots::SmallDots;
use crate::components::tooltip::WithTooltip;
use crate::util::confusable::{
    ConfusableTier, ImpersonationChecker, ImpersonationWarning, ProtectedName, ProtectedRole,
};
use crate::util::display_name::display_nickname;
use crate::util::ecies::unseal_bytes_with_secrets;
use dioxus::prelude::*;
use ed25519_dalek::{SigningKey, VerifyingKey};
use river_core::room_state::identity::IdentityExport;
use river_core::room_state::member::MembersV1;
use river_core::room_state::member::{AuthorizedMember, MemberId};
use river_core::room_state::ChatRoomParametersV1;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use crate::constants::ROOM_CONTRACT_WASM;
use crate::util::to_cbor_vec;
use freenet_stdlib::prelude::{ContractCode, ContractKey, Parameters};

/// Move focus back to the Members control after Escape closes the
/// search. The button stays mounted; the field does not.
fn focus_member_search_toggle() {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(button) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id("member-search-toggle"))
        else {
            return;
        };
        let _ = button
            .dyn_ref::<web_sys::HtmlElement>()
            .map(|element| element.focus());
    }
}

pub(crate) mod invitation_builder;
pub mod invite_member_modal;
pub mod member_info_modal;
mod newcomer_prompt;
use self::invite_member_modal::InviteMemberModal;

/// Pill-shaped indicator showing the live WebSocket connection state to
/// the local Freenet node. Rendered in `RoomList`'s bottom section so it
/// is visible to ALL users — including first-time / invite-flow users
/// who have no rooms yet. Bug #5 (Ivvor on Matrix, 2026-05-17): the
/// indicator previously lived inside `MemberList`, which returns empty
/// when no room is selected, leaving brand-new users with no signal
/// that their node WebSocket was broken.
///
/// Short labels only: Connected, Connecting, Disconnected, or an error
/// report's label ("Invalid operation", "Refreshing"). When there is an
/// error report, the current one or the last one kept through a reconnect
/// (`LAST_CONNECTION_ERROR`, cleared on Connected), hovering or focusing the
/// pill explains it and clicking copies its diagnostics. Its accessible name
/// carries the label shown ("WebSocket connection status: Connecting"),
/// even while the report it explains and copies is an earlier one.
///
/// Signal safety: both signals are read with `try_read()`. A contended read
/// keeps this instance's last good snapshot (never a made-up state, and the
/// copy button is not swapped out from under a click) and nudges, because a
/// failed `try_read` does not subscribe (freenet/river#555).
#[component]
pub fn ConnectionStatusIndicator() -> Element {
    let snapshot: std::rc::Rc<std::cell::RefCell<(SynchronizerStatus, Option<ErrorReport>)>> =
        use_hook(|| {
            std::rc::Rc::new(std::cell::RefCell::new((
                SynchronizerStatus::Connecting,
                None,
            )))
        });
    crate::util::signal_guard::anchor();
    let status = match SYNC_STATUS.try_read() {
        Ok(status) => status.clone(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            snapshot.borrow().0.clone()
        }
    };
    let last_error = match LAST_CONNECTION_ERROR.try_read() {
        Ok(last) => last.clone(),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            snapshot.borrow().1.clone()
        }
    };
    *snapshot.borrow_mut() = (status.clone(), last_error.clone());

    let reason = use_background_reason(&status);
    let (pill_classes, dot_classes, label) = match &status {
        SynchronizerStatus::Connected => ("text-text-muted", "bg-success", "Connected"),
        SynchronizerStatus::Connecting => ("text-text-muted", "bg-warning", "Connecting"),
        SynchronizerStatus::Disconnected => ("text-danger", "bg-error", "Disconnected"),
        SynchronizerStatus::Error(report) if report.is_progress() => {
            ("text-text-muted", "bg-warning", report.label)
        }
        SynchronizerStatus::Error(report) => ("text-danger", "bg-error", report.label),
    };
    // `retained_error`'s rule, applied here too: if one read above fell back
    // to the snapshot, the two values can be a render apart, and this keeps a
    // Connected pill from offering a stale error.
    let report = match status {
        SynchronizerStatus::Error(report) => Some(report),
        SynchronizerStatus::Connected => None,
        SynchronizerStatus::Connecting | SynchronizerStatus::Disconnected => last_error,
    };
    let name = format!("WebSocket connection status: {label}");
    let tip = report
        .as_ref()
        .map(|r| r.summary.clone())
        .or_else(|| reason.map(|r| r.text().1.to_owned()));
    let copy = report.as_ref().map(ErrorReport::diagnostics);

    rsx! {
        div { class: "tooltip-frame px-4 flex-shrink-0",
            div {
                class: "connection-pill {pill_classes}",
                role: "group",
                "aria-label": "{name}",
                "aria-busy": if reason.is_some() { "true" } else { "false" },
                "data-busy-reason": reason.map(|r| r.text().0),
                "data-testid": "connection-status-indicator",
                // The visual stays mounted while the control above it changes
                // between an explanation, a copy button and an idle status.
                span { class: "connection-pill-face", "aria-hidden": "true",
                    span {
                        class: "block w-[7px] h-[7px] rounded-full flex-shrink-0 {dot_classes}",
                        "data-testid": "connection-status-dot",
                    }
                    span { class: "connection-activity", "data-testid": "connection-activity-dots",
                        span { class: "connection-activity-clip", SmallDots {} }
                    }
                    span { class: "ml-2", "data-testid": "connection-status-label", "{label}" }
                }
                if let Some(tip) = tip {
                    WithTooltip {
                        tip,
                        copy,
                        class: "connection-pill-details tooltip-host--framed text-left",
                        test_id: "connection-status-details",
                        "aria-label": "{name}",
                        role: if report.is_none() { Some("group") } else { None },
                        tabindex: "0",
                    }
                }
            }
        }
    }
}

/// Collect the room secrets an inviter holds into the `(version, secret)`
/// list embedded in an [`Invitation`].
///
/// Sorted ascending by version so the invitation has a deterministic CBOR
/// encoding (the encoded string is fingerprinted for processed-invite
/// dedup, so it must be stable across decode/re-encode cycles). Returns an
/// empty `Vec` for an empty input — a public room, or a private room whose
/// inviting member holds no secret yet.
pub fn collect_invitation_secrets(secrets: &HashMap<u32, [u8; 32]>) -> Vec<(u32, [u8; 32])> {
    let mut out: Vec<(u32, [u8; 32])> = secrets.iter().map(|(&v, &s)| (v, s)).collect();
    out.sort_unstable_by_key(|(v, _)| *v);
    out
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Invitation {
    pub room: VerifyingKey,
    pub invitee_signing_key: SigningKey,
    pub invitee: AuthorizedMember,
    /// The room's symmetric secrets, one `(version, secret)` per version
    /// the inviting member holds. Lets the invitee decrypt a private room
    /// immediately on join, instead of being stuck on
    /// `[Encrypted message - secret vN not available]` until the room
    /// owner's chat-delegate comes online and back-fills an
    /// `encrypted_secrets` blob (Bug #6 / PR #276). Works even when a
    /// non-owner issues the invitation — the inviter already holds the
    /// secret; the room contract is untouched.
    ///
    /// Carried in plaintext, NOT ECIES-wrapped. That is not a confidentiality
    /// regression: the invitation already carries `invitee_signing_key` in
    /// the clear, so the whole artifact is a bearer credential — anyone who
    /// can read these bytes can already read everything the room secret
    /// protects. Plaintext also avoids decrypting attacker-influenced
    /// ciphertext on the join path (`river_core::ecies::decrypt` panics on a
    /// malformed blob, and the release build is `panic = "abort"`).
    ///
    /// Empty for public rooms and for invitations created before this field
    /// existed (`#[serde(default)]` keeps old links decodable).
    #[serde(default)]
    pub room_secrets: Vec<(u32, [u8; 32])>,
}

impl Invitation {
    /// Encode as base58 string
    pub fn to_encoded_string(&self) -> String {
        let mut data = Vec::new();
        ciborium::ser::into_writer(self, &mut data).expect("Serialization should not fail");
        bs58::encode(data).into_string()
    }

    /// Decode from base58 string
    pub fn from_encoded_string(s: &str) -> Result<Self, String> {
        let decoded = bs58::decode(s)
            .into_vec()
            .map_err(|e| format!("Base58 decode error: {}", e))?;
        ciborium::de::from_reader(&decoded[..]).map_err(|e| format!("Deserialization error: {}", e))
    }
}

/// Hand-written `Debug` that REDACTS `room_secrets`. The derived `Debug`
/// for `[u8; 32]` is fully transparent, so `{:?}`-logging an `Invitation`
/// (e.g. `info!("...{:?}", invitation)`) would print every room-secret
/// byte to the browser console. `room` and `invitee` are non-sensitive;
/// `SigningKey`'s own `Debug` is already non-exhaustive (it does not print
/// the secret), so it is safe to delegate to.
impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invitation")
            .field("room", &self.room)
            .field("invitee_signing_key", &self.invitee_signing_key)
            .field("invitee", &self.invitee)
            .field(
                "room_secrets",
                &format_args!("<{} room secret(s) redacted>", self.room_secrets.len()),
            )
            .finish()
    }
}

struct MemberDisplay {
    nickname: String,
    /// The short member-ID tag shown after the name when another current
    /// member's name folds to the same one (freenet/river#1213).
    id_tag: Option<String>,
    _member_id: MemberId,
    is_owner: bool,
    is_self: bool,
    invited_you: bool,
    sponsored_you: bool,
    invited_by_you: bool,
    in_your_network: bool,
    /// The 🛡 badge to show for this member in the current viewer's view, or
    /// `None` for no badge (#410). Same value — and therefore the same
    /// visibility rule and the same tooltip — the conversation's author line
    /// and the member-info modal use.
    deputy_badge: Option<DeputyBadge>,
    /// The ⚠ impersonation warning for this member, or `None`. Same value, and
    /// therefore the same tier rule and tooltip, the conversation's author line
    /// uses — both go through
    /// [`impersonation_warning_for_display`].
    ///
    /// **NOT mutually exclusive with `deputy_badge`.** The exemption is keyed on
    /// the name's SOURCE, not on the flagged member's privilege, so a deputy
    /// whose name collides with another protected name carries both badges.
    /// `a_shield_and_a_warning_can_both_render` pins it, and
    /// [`ImpersonationWarning::flagged_privilege`] is why the tooltip stays
    /// truthful in that case.
    impersonation: Option<ImpersonationWarning>,
}

fn is_member_sponsor(
    member_id: MemberId,
    members: &MembersV1,
    self_id: MemberId,
    params: &ChatRoomParametersV1,
) -> bool {
    // Check if member is in invite chain but not direct inviter
    if let Some(self_member) = members.members.iter().find(|m| m.member.id() == self_id) {
        if let Ok(chain) = members.get_invite_chain(self_member, params) {
            return chain.iter().any(|m| m.member.id() == member_id);
        }
    }
    false
}

fn is_in_your_network(member_id: MemberId, members: &MembersV1, self_id: MemberId) -> bool {
    // Check if this member was invited by someone you invited
    members.members.iter().any(|m| {
        m.member.id() == member_id
            && members.members.iter().any(|inviter| {
                inviter.member.id() == m.member.invited_by
                    && did_you_invite_member(inviter.member.id(), members, self_id)
            })
    })
}

fn did_you_invite_member(member_id: MemberId, members: &MembersV1, self_id: MemberId) -> bool {
    members
        .members
        .iter()
        .find(|m| m.member.id() == member_id)
        .map(|m| m.member.invited_by == self_id)
        .unwrap_or(false)
}

/// Structured render parts for a member row. Returned by
/// `member_display_parts` so the row can be rendered with plain Dioxus
/// text + icon children — no `dangerous_inner_html`, no HTML
/// concatenation. Member nicknames come from a member's own signed
/// `MemberInfoV1.preferred_nickname` blob and are attacker-controllable
/// bytes; rendering them via `dangerous_inner_html` previously allowed
/// a stored XSS (freenet/river#227).
#[derive(Clone, PartialEq)]
struct MemberDisplayParts {
    nickname: String,
    /// See [`MemberDisplay::id_tag`].
    id_tag: Option<String>,
    tags: Vec<MemberTag>,
    /// The avatar's text (`conversation::avatar::initials`).
    initials: String,
    /// The avatar's hue under this viewer's salt for the room, or `None` for
    /// the neutral disc. Same rule as the conversation's avatars.
    avatar_hue: Option<u16>,
    is_self: bool,
}

/// One badge in a member row.
///
/// `test_id` is what makes a badge addressable from a browser test. Every badge
/// carries one rather than only the ⚠, because they all share a single
/// anonymous render loop: giving one of them a handle and leaving the rest
/// glyph-matched just moves the brittleness. The ⚠ is the reason this exists —
/// the clipping bug it has already had once is exactly the class a browser test
/// catches and a unit test structurally cannot.
#[derive(Clone, PartialEq)]
struct MemberTag {
    glyph: &'static str,
    tooltip: String,
    test_id: &'static str,
}

impl MemberTag {
    fn new(glyph: &'static str, test_id: &'static str, tooltip: String) -> Self {
        Self {
            glyph,
            tooltip,
            test_id,
        }
    }
}

/// The line icon a relationship glyph is drawn as. `None` for the self
/// marker (drawn as "you") and the impersonation warning (drawn as itself, in
/// the warning colour); `member_tag_glyphs_all_have_a_drawing` pins that
/// nothing else falls through.
fn marker_icon(glyph: &str) -> Option<&'static str> {
    match glyph {
        "👑" => Some(CROWN_ICON_PATH),
        "🛡" => Some(SHIELD_ICON_PATH),
        "🔑" => Some(KEY_ICON_PATH),
        "🌐" => Some(GLOBE_ICON_PATH),
        "🎪" => Some(JOIN_ICON_PATH),
        "🔭" => Some(LINK_ICON_PATH),
        _ => None,
    }
}

/// A member-row marker, drawn from its glyph (the tag's meaning): the ⚠ stays
/// its glyph, in the warning colour; "you" is a muted word; every other mark
/// is a monochrome line icon. Its span carries the tooltip and label.
fn member_marker(glyph: &str) -> Element {
    let icon = marker_icon(glyph);
    match (glyph, icon) {
        ("⭐", _) => rsx! { span { class: "text-[12.5px] text-text-muted", "you" } },
        (_, Some(path)) => {
            rsx! { span { class: "text-text-muted inline-flex", {line_icon(path, 14)} } }
        }
        (other, None) => rsx! { span { class: "text-warning-text", "{other}" } },
    }
}

fn member_display_parts(member: &MemberDisplay) -> MemberDisplayParts {
    let mut tags: Vec<MemberTag> = Vec::new();

    // FIRST, so the warning sits immediately after the name it is about rather
    // than at the end of a run of relationship tags. A reader scanning the list
    // for an impostor should not have to parse "🔑 🌐 🎪" before reaching it.
    //
    // The test id mirrors the conversation side's
    // `message-author-impersonation-warning`, so one spec can address the same
    // badge on both surfaces.
    if let Some(warning) = member.impersonation.as_ref() {
        tags.push(MemberTag::new(
            crate::util::confusable::WARNING_GLYPH,
            "member-list-impersonation-warning",
            warning.tooltip(),
        ));
    }
    if member.is_owner {
        tags.push(MemberTag::new(
            "👑",
            "member-list-owner",
            "Room Owner".into(),
        ));
    }
    if member.is_self {
        tags.push(MemberTag::new("⭐", "member-list-self", "You".into()));
    }
    if member.invited_by_you {
        tags.push(MemberTag::new(
            "🔑",
            "member-list-invited-by-you",
            "Invited by You".into(),
        ));
    } else if member.in_your_network {
        tags.push(MemberTag::new(
            "🌐",
            "member-list-in-your-network",
            "In Your Network".into(),
        ));
    }
    if member.invited_you {
        tags.push(MemberTag::new(
            "🎪",
            "member-list-invited-you",
            "Invited You".into(),
        ));
    } else if member.sponsored_you {
        tags.push(MemberTag::new(
            "🔭",
            "member-list-invite-chain",
            "In Your Invite Chain".into(),
        ));
    }
    if let Some(badge) = member.deputy_badge.as_ref() {
        tags.push(MemberTag::new("🛡", "member-list-deputy", badge.tooltip()));
    }

    MemberDisplayParts {
        nickname: member.nickname.clone(),
        id_tag: member.id_tag.clone(),
        tags,
        initials: crate::components::conversation::avatar::initials(&member.nickname),
        avatar_hue: None,
        is_self: member.is_self,
    }
}

/// Lift the viewer's own row to the top of the member list (freenet/river#584).
///
/// The rest of the list is a viewer-scoped invite/deputy tree
/// (`deputy_display_order`, #410), so self is HOISTED out of it rather than
/// the tree being re-sorted: every other row keeps its relative position, and
/// `rotate_right` on the prefix is the stable form of "move this element to
/// the front".
///
/// What the hoist DOES cost, stated plainly so nobody re-derives it as a bug:
/// rows render as a FLAT list with no indentation (see `MemberList`'s `ul`),
/// so a member's parent is conveyed only by adjacency — and self's own
/// invitees/deputies are now adjacent to self's former neighbour instead of to
/// self. That is acceptable precisely BECAUSE nothing renders depth: with no
/// indentation the ordering never communicated parentage to begin with, and
/// the relationship badges (🔑 🌐 🎪 🔭, plus 🛡 whose tooltip names the
/// appointer) are what actually tell the viewer who invited or deputized whom.
/// Do not restate this as "the tree order is preserved" — it is preserved for
/// every row EXCEPT self's children.
///
/// No-op when the viewer isn't in the list at all (they may have joined and
/// not yet been ingested — the freenet/river#167 shape), or is the owner
/// (already at index 0). The ⭐ tag from `member_display_parts` is what makes
/// the pinned row visually distinct; no extra styling is needed here.
fn pin_self_to_top<T>(rows: &mut [(T, MemberId)], self_id: MemberId) {
    if let Some(pos) = rows.iter().position(|(_, id)| *id == self_id) {
        rows[..=pos].rotate_right(1);
    }
}

/// Order member IDs by DFS pre-order traversal of the invite tree.
/// Owner is the root; within siblings, order matches `members.members`
/// (sorted by MemberId after CRDT convergence).
/// Members with broken invite chains are appended at the end.
fn invite_tree_order(owner_id: MemberId, members: &MembersV1) -> Vec<MemberId> {
    let mut children_of: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
    for member in members.members.iter() {
        children_of
            .entry(member.member.invited_by)
            .or_default()
            .push(member.member.id());
    }

    let mut ordered = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![owner_id];
    while let Some(current) = stack.pop() {
        if !visited.insert(current) {
            continue;
        }
        ordered.push(current);
        if let Some(kids) = children_of.get(&current) {
            for &kid in kids.iter().rev() {
                stack.push(kid);
            }
        }
    }

    // Append any members not reachable from the owner (orphaned invite chains)
    for member in members.members.iter() {
        let id = member.member.id();
        if !visited.contains(&id) {
            ordered.push(id);
        }
    }

    ordered
}

/// Depth of `id` in the invite tree (owner = 0). `usize::MAX` if `id` is not
/// connected to the owner (broken chain) or hits a cycle.
fn invite_depth(
    id: MemberId,
    owner_id: MemberId,
    inviter_of: &HashMap<MemberId, MemberId>,
) -> usize {
    let mut d = 0usize;
    let mut cur = id;
    let mut guard = HashSet::new();
    while cur != owner_id {
        if !guard.insert(cur) {
            return usize::MAX; // cycle
        }
        match inviter_of.get(&cur) {
            Some(&next) => {
                d += 1;
                cur = next;
            }
            None => return usize::MAX, // not connected to owner
        }
    }
    d
}

/// Order the member list as a DISPLAY tree (#410), VIEWER-SCOPED to
/// viewer-relevant authority: a member is re-parented under a deputizer only if
/// that deputizer is in `viewer_relevant` — either a strict ancestor of the
/// viewer (their deputy could ban the viewer) OR the viewer themselves (the
/// viewer appointed this deputy). This is the SAME condition the 🛡 badge uses.
/// Rules:
/// - display-parent = the deputizer in `viewer_relevant` highest in the invite
///   tree (min invite depth; the owner, depth 0, wins), else the member's
///   inviter (unchanged position);
/// - a repositioned deputy carries their own invite-subtree with them;
/// - within a parent's children, repositioned deputies list before regular
///   invitees; each group keeps invite-tree order;
/// - CYCLE GUARD: if re-parenting a member under their deputizer would make the
///   member an ancestor of that deputizer (mutual / descendant deputization),
///   fall back to the inviter (and treat them as a regular invitee).
///
/// So an owner-deputized global mod rises to the top in EVERY view (including
/// the owner's own — the owner is in their own `viewer_relevant`); a non-owner
/// A's deputy rises under A for viewers in A's subtree AND in A's own view; a
/// deputy whose deputizers neither can-ban the viewer nor are the viewer keeps
/// their normal invite-tree position.
///
/// Display-only: every member appears exactly once; no authority/contract change.
fn deputy_display_order(
    owner_id: MemberId,
    members: &MembersV1,
    deputizers_of: &HashMap<MemberId, Vec<MemberId>>,
    viewer_relevant: &HashSet<MemberId>,
) -> Vec<MemberId> {
    let inviter_of: HashMap<MemberId, MemberId> = members
        .members
        .iter()
        .map(|m| (m.member.id(), m.member.invited_by))
        .collect();

    // Stable base order (invite tree) — used to order sibling groups and break ties.
    let base_order = invite_tree_order(owner_id, members);
    let base_rank: HashMap<MemberId, usize> = base_order
        .iter()
        .enumerate()
        .map(|(i, &id)| (id, i))
        .collect();

    // display_parent starts as the inviter; deputization may re-parent it.
    let mut display_parent: HashMap<MemberId, MemberId> = inviter_of.clone();
    let mut repositioned: HashSet<MemberId> = HashSet::new();

    // Is `ancestor` an ancestor of `node` in the current display tree?
    let is_ancestor =
        |ancestor: MemberId, node: MemberId, dp: &HashMap<MemberId, MemberId>| -> bool {
            let mut cur = node;
            let mut guard = HashSet::new();
            loop {
                if cur == ancestor {
                    return true;
                }
                if cur == owner_id || !guard.insert(cur) {
                    return false;
                }
                match dp.get(&cur) {
                    Some(&p) => cur = p,
                    None => return false,
                }
            }
        };

    // Process top-down (base order) so higher deputizers settle first.
    for &m in &base_order {
        if m == owner_id {
            continue;
        }
        let Some(deps) = deputizers_of.get(&m) else {
            continue;
        };
        // Only consider VIEWER-RELEVANT deputizers: a strict ancestor of the
        // viewer (their deputy could ban the viewer) or the viewer themselves
        // (the viewer appointed the deputy). Among those, choose the one highest
        // in the invite tree (owner wins). Tie-break by base order. If none is
        // relevant, the member keeps their normal invite-tree position.
        let chosen = deps
            .iter()
            .copied()
            .filter(|&d| viewer_relevant.contains(&d))
            .min_by_key(|&d| {
                (
                    invite_depth(d, owner_id, &inviter_of),
                    *base_rank.get(&d).unwrap_or(&usize::MAX),
                )
            });
        let Some(d) = chosen else {
            continue;
        };
        let inviter = inviter_of.get(&m).copied().unwrap_or(owner_id);
        if d == inviter {
            // Deputized by their own inviter: no move, but still a deputy (shown first).
            repositioned.insert(m);
        } else if !is_ancestor(m, d, &display_parent) {
            display_parent.insert(m, d);
            repositioned.insert(m);
        }
        // else: re-parenting would cycle → keep inviter, treat as regular invitee.
    }

    // Build display children: repositioned (deputies) first, then regular
    // invitees; each group in invite-tree order.
    let mut children: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
    for &m in &base_order {
        if m == owner_id {
            continue;
        }
        let p = display_parent.get(&m).copied().unwrap_or(owner_id);
        children.entry(p).or_default().push(m);
    }
    for kids in children.values_mut() {
        kids.sort_by_key(|&c| {
            (
                !repositioned.contains(&c),
                *base_rank.get(&c).unwrap_or(&usize::MAX),
            )
        });
    }

    // DFS from the owner.
    let mut ordered = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![owner_id];
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        ordered.push(cur);
        if let Some(kids) = children.get(&cur) {
            for &kid in kids.iter().rev() {
                stack.push(kid);
            }
        }
    }

    // Append any members unreachable from the owner (broken chains), in base order.
    for &m in &base_order {
        if !visited.contains(&m) {
            ordered.push(m);
        }
    }

    ordered
}

/// Filter a member's full set of deputizers to those the VIEWER cares about
/// (#410), preserving order: a deputizer in `viewer_relevant` — either a strict
/// ancestor of the viewer (their deputy could ban the viewer) OR the viewer
/// themselves (the viewer appointed this deputy). Drives which members get the
/// 🛡 badge and whose names its tooltip lists. `viewer_relevant` includes the
/// owner for every viewer (so a global moderator is relevant to everyone,
/// including the owner's own view) and the viewer's own id (so a mod you
/// appointed shows the shield in your view).
fn relevant_deputizers(
    deputizers: &[MemberId],
    viewer_relevant: &std::collections::HashSet<MemberId>,
) -> Vec<MemberId> {
    deputizers
        .iter()
        .copied()
        .filter(|id| viewer_relevant.contains(id))
        .collect()
}

/// Reverse map: for each deputy member, the members who have deputized them,
/// built from every member's CANONICAL signed `MemberInfo.deputies` (#410).
///
/// Routed through each member_id's canonical record (highest
/// `member_info_rank`), not a raw scan of `member_info.member_info` — `verify`
/// accepts duplicate member_info records per member_id (migration safety), and
/// unioning deputies across ALL of a member's duplicate records (rather than
/// reading only the converged/canonical one) can keep a revoked deputy grant
/// showing even after the revoke has won (freenet/river#411 round 8).
///
/// Since freenet/river#702 `member_info` also holds the records of members kept
/// as ban evidence, so this map can name removed appointers. Every caller
/// intersects it with [`viewer_relevant_deputizer_set`] (the owner, the viewer
/// and the viewer's strict ancestors, all present), which leaves them out.
pub(crate) fn build_deputizers_of(
    member_info: &river_core::room_state::member_info::MemberInfoV1,
) -> HashMap<MemberId, Vec<MemberId>> {
    let mut deputizers_of: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
    // Iterate appointers in a DETERMINISTIC order (sorted by MemberId), NOT
    // raw `HashSet` iteration order. The member row and the modal legend build
    // this map independently, so a nondeterministic order would let a member
    // with multiple deputizers show "room owner, you" in one place and "you,
    // room owner" in the other — and even reorder between renders. Sorting the
    // appointers makes each deputizer list (and thus the tooltip) stable and
    // identical across both call sites (freenet/river#451, Codex P3).
    let mut appointers: Vec<MemberId> = member_info
        .member_info
        .iter()
        .map(|mi| mi.member_info.member_id)
        .collect();
    appointers.sort_unstable();
    appointers.dedup();
    for appointer in appointers {
        let Some(canonical) = member_info.canonical(appointer) else {
            continue;
        };
        for deputy in &canonical.member_info.deputies {
            // SELF-DEPUTISATION IS NOT A GRANT. `MemberInfoV1::verify` bounds
            // the list length and checks the signature but never validates who
            // is in it, so any member can write `deputies: [self]` with a
            // custom client. Honouring that would let them render a genuine 🛡
            // on their own messages for their whole subtree — the same
            // impersonation this file's badge exists to make trustworthy,
            // achieved with a real badge instead of an emoji. It also grants
            // nothing: `is_ban_authorized` step 4 only consults a STRICT
            // ancestor's deputy list, so a self-grant is already inert for
            // authority. Ignore it for display too.
            if *deputy == appointer {
                continue;
            }
            // `MAX_DEPUTIES` bounds the LENGTH but nothing rejects repeats, so
            // `deputies: [sockpuppet; 64]` would otherwise name the same
            // appointer 64 times in the tooltip and bury the real content.
            let entry = deputizers_of.entry(*deputy).or_default();
            if !entry.contains(&appointer) {
                entry.push(appointer);
            }
        }
    }
    deputizers_of
}

/// The viewer-relevant set for the 🛡 deputy badge (#410): the viewer's STRICT
/// ancestors (members whose deputy could ban the viewer) unioned with the
/// viewer themselves (deputies they appointed). Strict ancestors are EMPTY for
/// the owner, so the owner sees the shield only for their own appointees; the
/// owner is always included so a global moderator (a deputy of the owner) is
/// relevant to every viewer.
pub(crate) fn viewer_relevant_deputizer_set(
    members: &MembersV1,
    owner_id: MemberId,
    self_member_id: MemberId,
) -> HashSet<MemberId> {
    // Strict ancestors of the viewer: the owner (of every non-owner) plus the
    // walk up the invite chain. `self` is deliberately NOT a strict ancestor.
    let mut set = HashSet::new();
    if self_member_id != owner_id {
        set.insert(owner_id);
    }
    let invited_by: HashMap<MemberId, MemberId> = members
        .members
        .iter()
        .map(|m| (m.member.id(), m.member.invited_by))
        .collect();
    let mut guard = HashSet::new();
    guard.insert(self_member_id);
    let mut cur = invited_by.get(&self_member_id).copied();
    while let Some(c) = cur {
        if !guard.insert(c) {
            break; // cycle guard
        }
        set.insert(c);
        if c == owner_id {
            break;
        }
        cur = invited_by.get(&c).copied();
    }
    // Union the viewer's own id (deputies the viewer appointed).
    set.insert(self_member_id);
    set
}

/// One appointer behind a 🛡 shield, kept as a TYPE rather than a string so a
/// surface cannot accidentally treat a nickname as a role label.
///
/// `Owner` and `You` are trusted: River decides them, and their wording is a
/// literal in this file. `Member` carries an attacker-chosen nickname and is
/// the reason this enum exists — see [`DeputyBadge::tooltip`] for what may and
/// may not be done with it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Appointer {
    /// The room owner. Rendered as the trusted label `"the room owner"`.
    Owner,
    /// The viewer themselves. Rendered as the trusted label `"you"`.
    You,
    /// Any other member, named by their decrypted `preferred_nickname`.
    ///
    /// **Attacker-controlled.** Never interpolate this into a flat sentence
    /// alongside a role label. The id is theirs, so a surface can add their
    /// member-ID tag when the name collides (freenet/river#1213).
    Member(String, MemberId),
}

/// `target`'s deputizers that are RELEVANT to the viewer, in the order the
/// member-list 🛡 badge shows them. An empty result means the shield does not
/// show for this viewer.
///
/// This is the single definition shared by the member-list row and the
/// member-info modal legend, so the shield's visibility and its
/// `Deputy (appointed by …)` tooltip cannot drift between the two
/// (freenet/river#451).
pub(crate) fn relevant_appointers(
    member_info: &river_core::room_state::member_info::MemberInfoV1,
    room_secrets: &HashMap<u32, [u8; 32]>,
    deputizers_of: &HashMap<MemberId, Vec<MemberId>>,
    viewer_relevant: &HashSet<MemberId>,
    owner_id: MemberId,
    self_member_id: MemberId,
    target: MemberId,
) -> Vec<Appointer> {
    // Classify rather than format. Resolving straight to a display string here
    // is what made the forgery possible: once an appointer is a `String`, the
    // difference between "River said this" and "a member typed this" is gone,
    // and every downstream surface has to remember a rule it cannot see.
    let appointer_of = |id: MemberId| -> Appointer {
        if id == owner_id {
            return Appointer::Owner;
        }
        if id == self_member_id {
            return Appointer::You;
        }
        Appointer::Member(
            member_info
                .canonical(id)
                .map(|mi| display_nickname(&mi.member_info.preferred_nickname, room_secrets))
                .unwrap_or_else(|| "an unknown member".to_string()),
            id,
        )
    };
    relevant_deputizers(
        deputizers_of.get(&target).map(Vec::as_slice).unwrap_or(&[]),
        viewer_relevant,
    )
    .into_iter()
    .map(appointer_of)
    .collect()
}

/// Everyone a ban of `target` would remove from the room: `target` themselves
/// PLUS their entire transitive invite subtree.
///
/// This mirrors what the contract actually does: a ban reaches the banned user
/// and their whole invite subtree (`reach_in`, read by
/// `MembersV1::resolve_bans`), which is private to the contract crate, so the
/// walk is recomputed here rather than approximated. (`cli/src/deputies.rs::invite_subtrees` is riverctl's mirror of
/// the same thing.)
///
/// Like the contract's version it carries a visited-set guard: the UI walks
/// whatever state it currently holds and must not hang on a malformed one.
pub(crate) fn ban_removal_set(members: &MembersV1, target: MemberId) -> HashSet<MemberId> {
    let mut children: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
    for m in &members.members {
        children
            .entry(m.member.invited_by)
            .or_default()
            .push(m.member.id());
    }

    let mut removed = HashSet::new();
    removed.insert(target);
    let mut stack = vec![target];
    while let Some(current) = stack.pop() {
        for child in children.get(&current).into_iter().flatten() {
            // `insert` gates the push, so a cycle terminates.
            if removed.insert(*child) {
                stack.push(*child);
            }
        }
    }
    removed
}

/// NOBODY MAY BAN THEMSELVES OUT OF THE ROOM (freenet/river#478).
///
/// ONE rule, stated once: compute the set the ban would remove
/// ([`ban_removal_set`]) and refuse if `banner` is in it. That covers the direct
/// self-ban (`banner == target`) and the transitive one (`target` is a strict
/// invite ancestor of `banner`, so the cascade sweeps the banner up with them)
/// as the single case they are — do NOT split this back into two special cases.
///
/// `is_ban_authorized` has no self-check, and step 3 (owner-appointed global
/// moderator) fires before anything that would stop it, so an owner-appointed
/// deputy is authorized to ban themselves AND their own ancestors. Before
/// freenet/river#702 such a ban took effect and took the banner's ENTIRE INVITE
/// SUBTREE with them (~105 members on the Official room for one misclick).
/// `MembersV1::resolve_bans` now voids a ban whose reach contains its issuer,
/// so the gate here spares the user a ban that would do nothing, and still
/// protects clients talking to an older room contract.
///
/// Returns the user-visible reason when the ban is refused, `None` when the rule
/// does not apply. The wording differs between the two routes because they read
/// very differently to the user, but the DECISION above is one computation.
pub(crate) fn self_removing_ban_reason(
    members: &MembersV1,
    banner: MemberId,
    target: MemberId,
) -> Option<&'static str> {
    if !ban_removal_set(members, target).contains(&banner) {
        return None;
    }
    Some(if banner == target {
        "You can't ban yourself. The ban would remove you, and everyone you \
         invited, from the room."
    } else {
        "You can't ban a member you joined the room through. A ban also removes \
         everyone the banned member invited, so this one would remove you, and \
         everyone you invited, along with them."
    })
}

/// Why a viewer with ban authority but too deep in the invite tree is not
/// offered Ban (the contract would drop the ban).
pub(crate) const ISSUER_TOO_DEEP_REASON: &str =
    "Bans only take effect from members at most four invites below the room \
     owner (fewer in rooms with a very small member limit). You joined further \
     down, so a ban from you would have no effect. Ask a moderator closer to \
     the owner.";

/// Whether the Ban action is offered for one (viewer, target) pair, and if not,
/// whether the viewer is owed an explanation.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum BanGate {
    /// The viewer holds ban authority and the ban is safe to offer.
    Allowed,
    /// The viewer holds ban authority, but the ban would remove the VIEWER from
    /// the room ([`self_removing_ban_reason`]). Carries the user-visible reason:
    /// the action is withheld from someone who would otherwise have had it, so
    /// silently hiding it would read as a bug.
    WouldRemoveViewer(&'static str),
    /// The viewer holds ban authority, but sits deeper in the invite tree than
    /// the room counts bans from, so a ban they signed would take no effect
    /// (`BansV1::issuer_within_depth_cap`). Carries the user-visible reason.
    IssuerTooDeep(&'static str),
    /// The viewer has no ban authority over this target. Nothing is owed — the
    /// action has never been offered here, so an explanation would just be noise
    /// for a capability they never had.
    NoAuthority,
}

/// The Ban-button gate (#410 / #411 round 4 D / #478).
///
/// Authority first, via [`MembersV1::is_ban_authorized`] (owner /
/// invite-ancestor / deputy) rather than bare invite-chain ancestry, so a DEPUTY
/// sees the Ban action for members in their deputizer's subtree — bare downstream
/// ancestry (`is_downstream`, still used for the "🔑 Invited by You" relationship
/// tag) would have hidden it.
///
/// Then the self-removal rule, applied to the OUTPUT of `is_ban_authorized`
/// rather than inside it. That placement is load-bearing: `is_ban_authorized`
/// grants owner-appointed global moderators authority at step 3, which reaches
/// a member's own ancestors, so a check wired into only one branch of that
/// ladder would not fire for exactly the deputies who can reach the most members.
pub(crate) fn ban_gate(
    members: &MembersV1,
    member_info: &river_core::room_state::member_info::MemberInfoV1,
    viewer: MemberId,
    target: MemberId,
    owner_id: MemberId,
    max_members: usize,
) -> BanGate {
    let members_by_id = members.members_by_member_id();
    if !MembersV1::is_ban_authorized(viewer, target, &members_by_id, member_info, owner_id) {
        return BanGate::NoAuthority;
    }
    if !river_core::room_state::ban::BansV1::issuer_within_depth_cap(
        viewer,
        members,
        owner_id,
        max_members,
    ) {
        return BanGate::IssuerTooDeep(ISSUER_TOO_DEEP_REASON);
    }
    match self_removing_ban_reason(members, viewer, target) {
        Some(reason) => BanGate::WouldRemoveViewer(reason),
        None => BanGate::Allowed,
    }
}

/// The 🛡 shield one member shows in one viewer's view.
///
/// Ian's semantics for the shield (2026-07): *"a deputy shield indicates 'this
/// user has been deputized WHICH ALLOWS THEM TO BAN ME', unless I'm also a
/// deputy in which case they can't ban me but I can still see that they're a
/// deputy."* So the shield is about the AUTHOR's authority over the VIEWER, and
/// it must NOT disappear when the viewer happens to be immune.
///
/// Those two halves are deliberately separate fields:
///
/// * `deputized_by` decides **visibility** — non-empty means show the shield.
///   It is the pre-existing viewer-relative predicate the member list and the
///   member-info modal already use ([`relevant_appointers`]), which never
///   consults the viewer's own deputy status, so the "still shows when I'm
///   immune" half holds by construction.
/// * `can_ban_viewer` decides only the **tooltip wording**, and is the real
///   contract-level answer from [`MembersV1::is_ban_authorized`] rather than an
///   approximation of it. The two can legitimately disagree: a deputy the
///   viewer appointed themselves shows the shield, but the viewer's grant
///   covers only the viewer's own subtree, so it gives no authority over the
///   viewer. They can ban the viewer only if another grant applies (a strict
///   ancestor of the viewer, or the owner, also deputized them).
#[derive(Clone, PartialEq, Debug)]
pub(crate) struct DeputyBadge {
    /// Viewer-relevant appointers. Never empty: an empty result means no badge
    /// at all, which is represented by the member being absent from the map.
    pub deputized_by: Vec<Appointer>,
    /// Whether this member can currently get the viewer removed from the room,
    /// directly or by a cascading ban of one of the viewer's ancestors. `None`
    /// when the badge is on the VIEWER'S OWN row: "can they ban you" is not a
    /// meaningful thing to say about yourself, and `is_ban_authorized` happily
    /// answers `true` for a global moderator asked about themselves.
    pub can_ban_viewer: Option<bool>,
}

impl DeputyBadge {
    /// Who appointed them, as a phrase built ONLY from trusted literals plus a
    /// count. No nickname reaches this string.
    ///
    /// **A `title=` attribute is a flat string, so quoting a nickname inside it
    /// is not a defense and must not be re-attempted.** The appointers used to
    /// be joined with `", "`, with the role labels left unquoted so a nickname
    /// could not pass as one. The forging primitive is the COMMA, not the
    /// quote: a plain-ASCII nickname of `Bob, the room owner, Carol` produced
    ///
    /// ```text
    /// Deputy (appointed by "Bob, the room owner, Carol"). Can ban you.
    /// ```
    ///
    /// against the legitimate `appointed by "Bob", the room owner, "Carol"`.
    /// Two quote glyphs shift position; nobody reads that at tooltip size. Any
    /// quote character works for the decorated variant (`U+201C`, `U+2033`,
    /// `U+FF02`, `U+00AB`…), and the payload above needs no quote at all, so
    /// denylisting characters cannot close it. Sanitising cannot either: every
    /// byte of the payload is a legitimate name character.
    ///
    /// So the tooltip names no member. The actual names are surfaced by the
    /// member-info modal, which renders them as SEPARATE elements where a
    /// comma inside one of them cannot span two of them.
    fn appointer_phrase(&self) -> String {
        let has = |want: &Appointer| self.deputized_by.contains(want);
        let others = self
            .deputized_by
            .iter()
            .filter(|a| matches!(a, Appointer::Member(..)))
            .count();

        let mut parts: Vec<String> = Vec::new();
        if has(&Appointer::Owner) {
            parts.push("the room owner".to_string());
        }
        if has(&Appointer::You) {
            parts.push("you".to_string());
        }
        match others {
            0 => {}
            1 => parts.push("another member".to_string()),
            n => parts.push(format!("{n} other members")),
        }

        // At most three parts (owner, you, the count), so this covers every
        // case without a general list-joiner.
        match parts.len() {
            0 => "nobody".to_string(),
            1 => parts.remove(0),
            2 => format!("{} and {}", parts[0], parts[1]),
            _ => format!("{}, {} and {}", parts[0], parts[1], parts[2]),
        }
    }

    /// The `title=` text: who appointed them, and what that means for you.
    ///
    /// One definition for all three surfaces (message author line, member-list
    /// row, member-info modal chip) so the shield cannot say different things
    /// in different places. That is the drift freenet/river#451 fixed for
    /// visibility, applied to the wording too.
    pub fn tooltip(&self) -> String {
        let appointers = self.appointer_phrase();
        match self.can_ban_viewer {
            Some(true) => format!("Deputy (appointed by {appointers}). Can ban you."),
            Some(false) => format!("Deputy (appointed by {appointers}). Cannot ban you."),
            None => format!("Deputy (appointed by {appointers})"),
        }
    }

    /// The appointers as individual display strings, for a surface that can
    /// render them as SEPARATE elements.
    ///
    /// Do NOT join these into one string — that reintroduces exactly the
    /// forgery [`Self::appointer_phrase`] exists to prevent. The only caller is
    /// the member-info modal, which emits one node per entry.
    ///
    /// A member whose name collides with another current member's carries
    /// their member-ID tag, as their name does everywhere else
    /// (freenet/river#1213).
    pub fn appointer_names(
        &self,
        name_tags: &crate::util::name_collision::NameTags<MemberId>,
    ) -> Vec<String> {
        self.deputized_by
            .iter()
            .map(|a| match a {
                Appointer::Owner => "the room owner".to_string(),
                Appointer::You => "you".to_string(),
                Appointer::Member(name, id) => {
                    crate::util::name_collision::tagged(name, name_tags.get(*id))
                }
            })
            .collect()
    }
}

/// Every member who shows a 🛡 shield in `self_member_id`'s view, keyed by
/// member id. Absent from the map ⇒ no shield.
///
/// Computed once per render rather than per message: the conversation asks this
/// for every message author, and the underlying `deputizers_of` /
/// `viewer_relevant` maps are O(members) to build.
///
/// Deliberately built from the SAME helpers as the member-list row and the
/// member-info modal legend, so the shield cannot mean one thing in the
/// conversation and another in the sidebar — the drift freenet/river#451 fixed
/// between the row and the modal.
pub(crate) fn deputy_badges_for_viewer(
    members: &MembersV1,
    member_info: &river_core::room_state::member_info::MemberInfoV1,
    room_secrets: &HashMap<u32, [u8; 32]>,
    owner_id: MemberId,
    self_member_id: MemberId,
) -> HashMap<MemberId, DeputyBadge> {
    let deputizers_of = build_deputizers_of(member_info);
    let viewer_relevant = viewer_relevant_deputizer_set(members, owner_id, self_member_id);
    // `is_ban_authorized` needs this map; build it once for the whole sweep.
    let members_by_id = members.members_by_member_id();

    deputizers_of
        .keys()
        .filter_map(|&target| {
            badge_for_target(
                &members_by_id,
                member_info,
                room_secrets,
                &deputizers_of,
                &viewer_relevant,
                owner_id,
                self_member_id,
                target,
            )
            .map(|badge| (target, badge))
        })
        .collect()
}

/// The impersonation checker for one viewer's view of one room (#488 follow-up).
///
/// ## The protected set is derived from room state, never hard-coded
///
/// It is exactly **the room owner, plus every member who shows a 🛡 shield in
/// this viewer's view**, each under whatever nickname they currently hold. That
/// is deliberately the SAME notion of "deputy" the shield uses — this takes
/// `deputy_badges` as a parameter rather than recomputing it, so there is
/// physically only one answer to "who is a deputy" and a deputize/revoke moves
/// the protected set with it on the next render. No list to maintain, and no
/// second definition to drift.
///
/// Reusing the viewer-relative badge map also makes the *scope* right: a
/// protected name is one whose authority this viewer would be fooled by, which
/// is precisely the set whose shield they can see.
///
/// ## Which names get protected: the filters in `claimed_name`
///
/// A privileged member contributes a name only if they CHOSE it. Four ways a
/// rendered name is not a chosen one, and all four are filtered:
///
/// * **No `member_info` record, or a nickname that fails to decrypt ⇒ not
///   protected.** The unseal is tested directly, so a change to the
///   `"[Encrypted: …]"` placeholder's wording cannot reopen it.
/// * **`"Unknown"` ⇒ not protected.** That is the fallback both render surfaces
///   use for a member with no record yet, so protecting it would flag every
///   such member at once during a sync gap.
/// * **`UNNAMED` ⇒ not protected.** The placeholder for a nickname that
///   sanitises to nothing, shared by a whole class of members.
/// * **A generated handle ⇒ not protected.** A member who never typed a
///   nickname wears one of the 10,000 handles River derived from their key
///   ([`crate::nickname::is_generated_handle`]). Two members can be assigned the
///   same one, which is a collision River created rather than an imitation
///   either of them performed; with ~120 members in a room it is more likely
///   than not that some pair shares a handle. Protecting an unclaimed name would
///   turn that birthday collision into an accusation.
///
/// **The last three are compared by SKELETON, not by string equality**, because
/// the matcher they gate compares skeletons. An exact-string filter is a guard
/// that is weaker than the thing it guards: `amber worm`, `AmberWorm` and
/// `Arnber Worm` are all "not a generated handle" to `==`, yet all three tier-1
/// match the member River assigned `Amber Worm`. No attacker is needed — a
/// moderator who simply styles their own name in lower case would otherwise put
/// "this member is NOT a moderator" on every member holding that handle.
/// `a_confusable_variant_of_a_generated_handle_is_not_protected` and
/// `an_unknown_named_deputy_is_not_protected` pin it.
///
/// The identity exemption must never depend on a name: a member filtered out
/// here is still exempt from being accused of impersonating *themselves*,
/// because the exemption is keyed on [`ProtectedName::source`] and a name that
/// never enters the set can never accuse anyone. See
/// [`ImpersonationChecker::check`].
pub(crate) fn impersonation_checker_for_viewer(
    member_info: &river_core::room_state::member_info::MemberInfoV1,
    room_secrets: &HashMap<u32, [u8; 32]>,
    owner_id: MemberId,
    deputy_badges: &HashMap<MemberId, DeputyBadge>,
) -> ImpersonationChecker {
    // The name this member has CLAIMED, or `None` if they have not claimed one.
    //
    // `display_nickname` can return three strings the member never chose, and
    // ALL THREE must be filtered — each is a pure function of something other
    // than the nickname, so it is shared by a whole CLASS of members, and
    // protecting it accuses every one of them at once:
    //
    //   * no `member_info` record  -> `"Unknown"`   (the `?` below)
    //   * sanitises to empty       -> `UNNAMED`
    //   * decryption failed        -> `"[Encrypted: {len} bytes, v{version}]"`
    //
    // The third is the worst. In a private room the viewer's `secrets` map is
    // `#[serde(skip)]` and rebuilt after every ingestion, so there is a real
    // window where it is empty or missing a version. During it the owner's name
    // becomes e.g. `"[Encrypted: 12 bytes, v0]"` — and so does the name of
    // EVERY member whose nickname is also 12 bytes at v0. In a large room that
    // is a dozen simultaneous false accusations with no attacker present.
    //
    // The unseal is tested DIRECTLY rather than by matching the `"[Encrypted:"`
    // prefix, so a future change to the placeholder's wording cannot silently
    // reopen this. (`conversation.rs` filters `UNNAMED` out of mention
    // autocomplete for the same reason.)
    //
    // **The placeholder and handle checks compare SKELETONS, not strings.** The
    // matcher these filters gate compares folds, so an `==` filter is weaker
    // than the thing it guards and is simply walked around: `unknown`,
    // `Unkn0wn` and `Unknovvn` are all `!= "Unknown"` yet all three tier-1 match
    // every member rendering as `Unknown`, and the whole `Amber Worm` family
    // (`amber worm`, `AmberWorm`, `Arnber Worm`, ...) does the same to a
    // generated handle. See [`crate::nickname::folds_to_generated_handle`].
    let claimed_name = |id: MemberId| -> Option<String> {
        let sealed = &member_info.canonical(id)?.member_info.preferred_nickname;
        if unseal_bytes_with_secrets(sealed, room_secrets).is_err() {
            return None;
        }
        let name = display_nickname(sealed, room_secrets);
        for placeholder in [
            crate::util::display_name::UNNAMED,
            crate::util::display_name::UNKNOWN_MEMBER,
        ] {
            if crate::util::confusable::folds_together(&name, placeholder) {
                return None;
            }
        }
        (!crate::nickname::folds_to_generated_handle(&name)).then_some(name)
    };

    let mut protected = Vec::new();
    if let Some(name) = claimed_name(owner_id) {
        protected.push(ProtectedName::new(ProtectedRole::Owner, name, owner_id));
    }
    // Sorted, because `deputy_badges` is a `HashMap` and two deputies can share
    // a skeleton (a sockpuppet deputised under a real deputy's name). Raw map
    // order would let the tooltip name a different victim between renders — the
    // same nondeterminism `build_deputizers_of` sorts away for the shield.
    let mut deputies: Vec<MemberId> = deputy_badges.keys().copied().collect();
    deputies.sort_unstable();
    for id in deputies {
        // **EVERY badged deputy contributes a name, whoever appointed them.**
        //
        // There was a gate here that admitted only deputies appointed by the
        // OWNER or by the viewer themselves. It was removed deliberately, and
        // it must not come back — see
        // `the_protected_set_is_not_gated_on_the_appointer`, which pins its
        // absence.
        //
        // The gate was written on the assumption that the owner appoints the
        // moderators. In the live Freenet Official room that is simply false:
        // all five deputy grants are issued by `Invite Bot`, not by the owner.
        // So the gate protected exactly one name — the owner's own — and left
        // every actual moderator's name unprotected, which is the impersonation
        // this feature exists to catch. A gate that switches the feature off in
        // the only room that has ever needed it is worse than no gate.
        //
        // **The accepted cost, stated plainly.** `MemberInfoV1::verify`
        // validates only the LENGTH of a `deputies` list and the signer's own
        // signature — never who is in it. So any strict ancestor of the viewer
        // can deputise a sockpuppet, name it after an innocent member, and have
        // that innocent member render "this member is NOT a moderator" across
        // the attacker's invite subtree. That is a real harm and it is now
        // reachable; `a_sockpuppet_can_inject_a_protected_name` pins it as an
        // accepted cost rather than letting it be rediscovered by an accused
        // member. It is bounded by the three filters below (`claimed_name`),
        // which are skeleton-based precisely because an exact-string filter is
        // trivially side-stepped by the same attacker.
        //
        // Self-deputisation is still ignored, upstream in
        // `viewer_relevant_deputizer_set` — a member cannot bootstrap
        // themselves into the badge map, so they cannot reach this loop alone.
        if let Some(name) = claimed_name(id) {
            protected.push(ProtectedName::new(ProtectedRole::Deputy, name, id));
        }
    }

    ImpersonationChecker::new(protected)
}

/// The impersonation warning a surface actually RENDERS for one member, if any.
///
/// **Any surface that renders the warning must go through this**, not
/// [`ImpersonationChecker::check`] directly, because it carries the tier
/// decision and the truthful-tooltip decision — and a surface that skipped it
/// would show a badge the other surfaces do not, which is exactly the
/// cross-surface drift freenet/river#451 fixed for the shield.
///
/// ## Which surfaces render it, and which do NOT
///
/// This used to claim "every render surface must go through this", which was
/// false and is the class of stale comment this file's credibility depends on
/// not having. The warning is rendered on **three** surfaces today:
///
/// * the member-list row ([`MemberList`]),
/// * the conversation's message author line, and
/// * the member-info modal, which is the only one that renders the warning's
///   sentence as VISIBLE TEXT rather than a `title=` tooltip. That matters
///   because `title=` never fires on touch: on a phone the other two can show
///   the glyph and nothing else, so the modal is where a reader who taps the
///   name finds out what it means (freenet/river#494).
///
/// It is NOT rendered on the DM thread and DM rail, @mention chips and
/// autocomplete, notifications, or reaction tooltips. Those show a nickname
/// with no warning beside it. The DM thread is the most consequential of the
/// gaps: it is a 1:1 surface, which is where a victim is most likely to act on
/// perceived authority.
///
/// Adding a surface is a one-line call to this function plus the glyph; the
/// reason not to do it blindly is that each surface needs its own
/// [`privilege_in_view`] answer and its own layout for a badge that must not
/// be clipped.
///
/// ## Only [`ConfusableTier::Identical`] is rendered
///
/// The engine also reports [`ConfusableTier::NearMiss`] (within a small,
/// length-scaled edit distance). This UI drops it, on measured evidence rather
/// than taste: River assigns every member one of 10,000 generated handles, and
/// `Amber Worm` / `Ember Worm` are one edit apart, so the near-miss tier accuses
/// a pair of members River itself created — before any attacker acts. Tier 1 is
/// clean on the same population (no two handles share a skeleton). Both facts
/// are pinned in [`crate::util::confusable`] by
/// `generated_handles_never_fold_to_the_same_skeleton` and
/// `generated_handles_are_within_the_near_miss_budget`.
///
/// The cost is real and accepted: `Ian Clark` no longer warns for the moderator
/// `Ian Clarke`. That is the right trade here, because a false accusation is
/// not a symmetric error — it lands on an innocent member, it is visible to the
/// whole room, and a badge that fires on ordinary near-duplicates trains people
/// to ignore the badge that catches the real thing. What remains for the
/// near-miss case is the disambiguator River already shows on both surfaces:
/// the member ID, on hover, next to every name.
///
/// So the rendered signal means something narrow and checkable: **these two
/// names fold to the same skeleton.** That is *almost* "they are visually the
/// same string", and the difference matters enough to state: the fold also
/// drops spaces, so `Host Fat` matches `HostFat` and `Jo Anna` matches
/// `Joanna` — names a reader can plainly tell apart. That rule earns its place
/// by catching `IanClarke`, and its cost is enumerated in
/// [`crate::util::confusable`]'s "Honest limits" and pinned row by row in
/// `documented_accepted_collisions`.
pub(crate) fn impersonation_warning_for_display(
    checker: &ImpersonationChecker,
    member_id: MemberId,
    display_name: &str,
    // The privilege the FLAGGED member holds in this viewer's view, from
    // [`privilege_in_view`]. Not derivable from the checker: it is the badge
    // map's answer, not the protected set's. Drives the tooltip only — it never
    // suppresses the badge.
    flagged_privilege: Option<ProtectedRole>,
) -> Option<ImpersonationWarning> {
    // `check_identical` rather than `check(..).filter(..)`: the filtered form
    // still ran the full Damerau sweep for every NON-matching member on every
    // render, in both surfaces, only to throw the result away.
    let warning = checker.check_identical(member_id, display_name);
    debug_assert!(
        warning
            .as_ref()
            .is_none_or(|w| w.tier == ConfusableTier::Identical),
        "only the Identical tier may reach a render surface"
    );
    warning.map(|w| ImpersonationWarning {
        flagged_privilege,
        ..w
    })
}

/// The short member-ID tag rendered after `name` when another current member's
/// name folds to the same one, or `name` ends like a tag itself
/// (freenet/river#1213): `Ravon · 6TYP`. Its tooltip says which.
///
/// One rendering for every surface that shows a name as markup, so the tag
/// reads the same in the conversation, the member list and the dialogs. The
/// separator is part of the text, so a copied name keeps it. Plain-text
/// surfaces (tooltips, notifications) use
/// [`crate::util::name_collision::tagged`] instead.
pub(crate) fn member_id_tag(test_id: &str, name: &str, tag: &str) -> Element {
    let sep = crate::util::name_collision::NAME_TAG_SEPARATOR;
    let why = crate::util::name_collision::tag_tooltip(name);
    rsx! {
        span {
            "data-testid": "{test_id}",
            // `leading-none`: in running text the mono face at 0.85em would
            // otherwise make a line taller only when a collision exists.
            class: "member-id-tag font-normal font-mono text-[0.85em] leading-none text-text-muted whitespace-nowrap",
            title: why,
            "{sep}{tag}"
        }
    }
}

/// The privilege `member_id` holds in this viewer's view, if any.
///
/// One definition for every surface, from the same badge map the 🛡 and the
/// protected set come from, so "does this member hold privilege" cannot get
/// three answers in three places.
///
/// The owner outranks a deputy grant: a room owner who is also somehow in
/// `deputy_badges` is described as the owner.
pub(crate) fn privilege_in_view(
    member_id: MemberId,
    owner_id: MemberId,
    deputy_badges: &HashMap<MemberId, DeputyBadge>,
) -> Option<ProtectedRole> {
    if member_id == owner_id {
        Some(ProtectedRole::Owner)
    } else if deputy_badges.contains_key(&member_id) {
        Some(ProtectedRole::Deputy)
    } else {
        None
    }
}

/// [`deputy_badges_for_viewer`] for a SINGLE member. Same predicate, same
/// tooltip; only the sweep is narrowed.
///
/// It exists because a caller wanting one member's badge should not decrypt
/// every deputy's appointer nicknames — in a private room that is an ECIES
/// unseal per appointer.
///
/// Its only caller today, the member-info modal, no longer collects that
/// saving in full: since freenet/river#494 that modal ALSO builds the whole
/// map, because `impersonation_checker_for_viewer` needs it to explain the ⚠
/// in visible text (`title=` never fires on touch). The shield stays on this
/// path deliberately — it is pinned by `modal_renders_deputy_shield_via_
/// shared_helper` and by two Playwright specs — so the duplicate sweep is
/// known and accepted on a click-opened, single-member surface. Reading the
/// shield out of that map instead would be equivalent
/// (`deputy_badges_for_viewer` keys are exactly the targets `badge_for_target`
/// answers `Some` for), and is the obvious cleanup if this ever shows up in a
/// profile.
pub(crate) fn deputy_badge_for_viewer(
    members: &MembersV1,
    member_info: &river_core::room_state::member_info::MemberInfoV1,
    room_secrets: &HashMap<u32, [u8; 32]>,
    owner_id: MemberId,
    self_member_id: MemberId,
    target: MemberId,
) -> Option<DeputyBadge> {
    let deputizers_of = build_deputizers_of(member_info);
    let viewer_relevant = viewer_relevant_deputizer_set(members, owner_id, self_member_id);
    badge_for_target(
        &members.members_by_member_id(),
        member_info,
        room_secrets,
        &deputizers_of,
        &viewer_relevant,
        owner_id,
        self_member_id,
        target,
    )
}

/// The single definition of "does `target` show a shield to this viewer, and
/// what does its tooltip say". Both public entry points route through here so
/// the sweep and the single lookup cannot disagree.
#[allow(clippy::too_many_arguments)]
fn badge_for_target(
    members_by_id: &HashMap<MemberId, &AuthorizedMember>,
    member_info: &river_core::room_state::member_info::MemberInfoV1,
    room_secrets: &HashMap<u32, [u8; 32]>,
    deputizers_of: &HashMap<MemberId, Vec<MemberId>>,
    viewer_relevant: &HashSet<MemberId>,
    owner_id: MemberId,
    self_member_id: MemberId,
    target: MemberId,
) -> Option<DeputyBadge> {
    // The OWNER never carries a deputy shield. Their authority is inherent,
    // not delegated, so "Deputy (appointed by …)" would be false. And nothing
    // in `MemberInfoV1::verify` stops a member from listing the owner in their
    // own `deputies`, which would otherwise let anyone in the viewer's invite
    // chain paint a fabricated appointment onto the owner.
    if target == owner_id {
        return None;
    }
    let deputized_by = relevant_appointers(
        member_info,
        room_secrets,
        deputizers_of,
        viewer_relevant,
        owner_id,
        self_member_id,
        target,
    );
    if deputized_by.is_empty() {
        return None;
    }
    let can_ban_viewer = (target != self_member_id).then(|| {
        // A ban CASCADES to the banned member's whole invite subtree
        // (the ban's reach in `MembersV1::resolve_bans`), so "can they ban you" is not
        // just `is_ban_authorized(target, viewer)`: someone who can ban anyone
        // the viewer descends from removes the viewer too. `viewer_relevant`
        // is exactly {owner} ∪ the viewer's strict ancestors ∪ {viewer}, which
        // is the full victim set; the owner is never a valid ban target so
        // that entry always answers `false`.
        viewer_relevant.iter().any(|&victim| {
            MembersV1::is_ban_authorized(target, victim, members_by_id, member_info, owner_id)
        })
    });
    Some(DeputyBadge {
        deputized_by,
        can_ban_viewer,
    })
}

/// One row of the members panel's Newcomers group.
#[derive(Clone, PartialEq)]
struct NewcomerRow {
    id: MemberId,
    name: String,
    initials: String,
    hue: Option<u16>,
    is_self: bool,
    /// The member-ID tag when the newcomer's name collides with another current
    /// member's (freenet/river#1213).
    id_tag: Option<String>,
    /// The ⚠ impersonation warning, from the same check member rows and the
    /// conversation's authors use: a newcomer may take any name.
    warning: Option<ImpersonationWarning>,
    /// Offer the Ban button: the reader is the owner or an owner deputy, this
    /// device can sign the ban, and the contract would take it (`BanContext`).
    can_ban: bool,
    /// What the row's "new" marker does for this reader: a label, or the
    /// one-click Sponsor control (freenet/river#1222).
    sponsor_mode: crate::components::conversation::newcomer_sponsor::MarkerMode,
    latest_message: Option<river_core::room_state::message::MessageId>,
}

/// The rows whose name contains the search text (already lowercased); all of
/// them for an empty search.
fn filter_newcomer_rows(rows: Vec<NewcomerRow>, needle: &str) -> Vec<NewcomerRow> {
    rows.into_iter()
        .filter(|r| needle.is_empty() || r.name.to_lowercase().contains(needle))
        .collect()
}

/// The newcomers of the room as panel rows: the reader's own row first, then
/// the room's order. Names come from the member info the newcomer signed; a
/// newcomer who has not published one reads as an unknown member.
fn newcomer_rows(
    room_data: &crate::room_data::RoomData,
    owner: &VerifyingKey,
    latest_messages: &HashMap<MemberId, river_core::room_state::message::MessageId>,
) -> Vec<NewcomerRow> {
    use crate::components::conversation::{avatar, newcomer_ban};
    let state = &room_data.room_state;
    let newcomers = newcomer_ban::newcomers_of(state, owner);
    if newcomers.is_empty() {
        return Vec::new();
    }
    let me = room_data.self_member_id();
    // The same rule as the message menu: the owner or a deputy, with a key to sign.
    let ban = newcomer_ban::ban_context_for(room_data, owner);
    let sponsor = crate::components::conversation::newcomer_sponsor::SponsorContext::for_room(
        room_data, owner,
    );
    let salt = crate::avatar_salt::salt_for_render(&owner.to_bytes());
    // The ⚠ checker, built ONCE before the rows, exactly as `MemberList` builds it.
    let owner_id = MemberId::from(owner);
    let deputy_badges = match me {
        Some(me) => deputy_badges_for_viewer(
            &state.members,
            &state.member_info,
            &room_data.secrets,
            owner_id,
            me,
        ),
        None => HashMap::new(),
    };
    let impersonation = impersonation_checker_for_viewer(
        &state.member_info,
        &room_data.secrets,
        owner_id,
        &deputy_badges,
    );
    // The member-ID tags, built ONCE before the rows like the checker.
    let name_tags =
        crate::util::name_collision::name_tags_for_room(state, owner, &room_data.secrets);
    let mut rows: Vec<NewcomerRow> = newcomers
        .into_iter()
        .map(|n| {
            let name = state
                .member_info
                .canonical(n.id)
                .map(|mi| display_nickname(&mi.member_info.preferred_nickname, &room_data.secrets))
                .unwrap_or_else(|| crate::util::display_name::UNKNOWN_MEMBER.to_string());
            let warning = impersonation_warning_for_display(
                &impersonation,
                n.id,
                &name,
                privilege_in_view(n.id, owner_id, &deputy_badges),
            );
            NewcomerRow {
                id: n.id,
                initials: avatar::initials(&name),
                hue: salt
                    .as_ref()
                    .map(|s| avatar::display_hue(s, &n.vk.to_bytes())),
                is_self: Some(n.id) == me,
                id_tag: name_tags.get(n.id).map(str::to_owned),
                warning,
                can_ban: ban.as_ref().is_some_and(|c| c.can_ban(n.id)),
                sponsor_mode: sponsor.mode(n.id),
                latest_message: latest_messages.get(&n.id).cloned(),
                name,
            }
        })
        .collect();
    // Stable: your own row first, the rest in the room's order.
    rows.sort_by_key(|r| !r.is_self);
    rows
}

#[component]
pub fn MemberList() -> Element {
    // Provided by `App`, so the user wait dots can tell these modals cover
    // the conversation (`user_wait_dots::LocalModals`).
    let local_modals = use_context::<crate::components::user_wait_dots::LocalModals>();
    let mut invite_modal_active = local_modals.invite_member;
    let mut export_modal_active = local_modals.export_identity;
    // Hidden until the Members heading is clicked, so a quiet room
    // does not spend a row on a box nobody is using (freenet/river#493).
    let member_search_open = use_signal(|| false);
    let mut member_query = use_signal(String::new);
    // `MemberList` stays mounted across room switches, so without this the
    // last room's query would filter the next room. Compared in render and
    // reset through `defer()`, like the description in `conversation.rs`.
    let member_search_room = use_signal(|| None::<VerifyingKey>);
    if let Ok(open_room) = CURRENT_ROOM.try_read().map(|room| room.owner_key) {
        let moved = member_search_room
            .try_read()
            .is_ok_and(|searched| *searched != open_room);
        if moved {
            crate::util::defer(move || {
                let open_room = CURRENT_ROOM.peek().owner_key;
                if member_search_room
                    .try_peek()
                    .is_ok_and(|searched| *searched != open_room)
                {
                    crate::util::try_set(member_search_room, open_room);
                    crate::util::try_set(member_search_open, false);
                    crate::util::try_set(member_query, String::new());
                }
            });
        }
    }

    let members = use_memo(move || {
        // freenet/river#555: keep a dependency the nudge can wake, so a contended
        // ROOMS pass cannot leave the member list stuck until the reader changes
        // rooms.
        crate::util::signal_guard::anchor();
        let room_owner = CURRENT_ROOM.read().owner_key?;

        let Ok(rooms_read) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return None;
        };
        let room_data = rooms_read.map.get(&room_owner)?;
        let room_state = room_data.room_state.clone();
        // The avatar salt, a second fallible read: on contention the list
        // still renders, with neutral avatars, and the nudge re-runs the memo
        // (dioxus-signal-safety.md). Asked for here too, not only by the
        // history: a room with no messages renders no history rows.
        crate::avatar_salt::ensure_avatar_salt(room_owner.to_bytes());
        let avatar_salt = crate::avatar_salt::salt_for_render(&room_owner.to_bytes());
        // `None` when this build holds no locally-known identity for the room.
        // The roster is public room state and stays fully readable; only the
        // per-row "relationship to me" flags (is_self, invited_you, sponsor,
        // network), the viewer-relative 🛡 badge and the self-pin depend on
        // this id, and each degrades to its "not me" answer below. Bailing
        // here instead would empty the whole member panel.
        let self_member_id: Option<MemberId> = room_data.self_member_id();
        let owner_id: MemberId = room_owner.into();

        let member_info = &room_state.member_info;
        let members = &room_state.members;
        let room_secrets = &room_data.secrets;

        let params = ChatRoomParametersV1 { owner: room_owner };

        // Reverse map: for each deputy member, who has deputized them (#410).
        // Built from every member's signed `MemberInfo.deputies`, so the 🛡
        // badge tooltip can name the appointer(s) rather than a generic label,
        // and so the list can be ordered by deputizer. Shared with the
        // member-info modal legend via `build_deputizers_of` so the two never
        // drift (freenet/river#451).
        let deputizers_of = build_deputizers_of(member_info);

        // The relevance set for BOTH the 🛡 badge and the display ordering
        // (#410, Ian's final call): a deputizer matters to this viewer if it is
        // a strict ancestor of the viewer (their deputy could ban the viewer)
        // OR is the viewer themselves (the viewer appointed the deputy). Shared
        // with the modal legend via `viewer_relevant_deputizer_set` (#451).
        // With no identity there is no viewer for these to be relative TO, so
        // both degrade to empty: no shield shows, and the display order falls
        // back to the plain tree. An arbitrary stand-in viewer id would instead
        // assert a relevance that is not this reader's.
        let viewer_relevant = match self_member_id {
            Some(self_member_id) => {
                viewer_relevant_deputizer_set(members, owner_id, self_member_id)
            }
            None => HashSet::new(),
        };

        // The badge (visibility + tooltip) for every member, shared verbatim
        // with the conversation's author lines.
        let deputy_badges = match self_member_id {
            Some(self_member_id) => deputy_badges_for_viewer(
                members,
                member_info,
                room_secrets,
                owner_id,
                self_member_id,
            ),
            None => HashMap::new(),
        };

        // The ⚠ impersonation checker, built ONCE here from the badge map above
        // — never inside the per-member loop below, which would re-fold every
        // protected name (and, in a private room, re-unseal every protected
        // nickname) once per member. `check` is the per-member hot path.
        let impersonation =
            impersonation_checker_for_viewer(member_info, room_secrets, owner_id, &deputy_badges);

        // The member-ID tags for names that collide (freenet/river#1213), built
        // ONCE here for the same reason as the checker: one O(members) pass, not
        // one per row.
        let name_tags =
            crate::util::name_collision::name_tags_for_room(&room_state, &room_owner, room_secrets);

        // Order the list as a DISPLAY tree, VIEWER-SCOPED: a member renders under
        // a deputizer only if that deputizer is viewer-relevant — so a global mod
        // rises to the top for everyone (including the owner's own view), a
        // non-owner's deputy rises within that member's subtree and in that
        // member's own view, and a deputy you appointed rises under you (#410).
        let ordered_ids = deputy_display_order(owner_id, members, &deputizers_of, &viewer_relevant);

        // Build display list in tree order
        let mut all_members = Vec::new();
        for &member_id in &ordered_ids {
            let is_owner = member_id == owner_id;

            let nickname = member_info
                .canonical(member_id)
                .map(|mi| display_nickname(&mi.member_info.preferred_nickname, room_secrets))
                .unwrap_or_else(|| crate::util::display_name::UNKNOWN_MEMBER.to_string());

            // Computed from the RENDERED `nickname` above, not the raw sealed
            // bytes: the checker compares what the reader actually sees, so it
            // must be fed post-`display_nickname` text. Feeding it the raw
            // nickname would compare a string nobody is shown.
            //
            // `member_id` is the id of the member this ROW is for. Passing
            // `self_member_id` here compiles, passes every behavioural test, and
            // puts ⚠ on the genuine owner and every genuine moderator — the
            // argument is pinned by
            // `impersonation_warning_is_wired_into_every_render_surface`.
            let impersonation_warning = impersonation_warning_for_display(
                &impersonation,
                member_id,
                &nickname,
                privilege_in_view(member_id, owner_id, &deputy_badges),
            );

            let member_display = MemberDisplay {
                id_tag: name_tags.get(member_id).map(str::to_owned),
                nickname,
                _member_id: member_id,
                is_owner,
                // Each of these is a statement ABOUT the local user, so with no
                // known identity every one is `false` — the row renders with no
                // relationship tags rather than claiming a wrong one.
                is_self: Some(member_id) == self_member_id,
                invited_you: self_member_id
                    .is_some_and(|me| members.is_inviter_of(member_id, me, &params)),
                sponsored_you: if is_owner {
                    false
                } else {
                    self_member_id
                        .is_some_and(|me| is_member_sponsor(member_id, members, me, &params))
                },
                invited_by_you: if is_owner {
                    false
                } else {
                    self_member_id.is_some_and(|me| did_you_invite_member(member_id, members, me))
                },
                in_your_network: if is_owner {
                    false
                } else {
                    self_member_id.is_some_and(|me| is_in_your_network(member_id, members, me))
                },
                // The 🛡 badge shows when a deputy is viewer-relevant (#410):
                // a deputizer that is a strict ancestor of self (their deputy
                // could ban the viewer) OR is the viewer themselves (you
                // appointed them). A deputy of the OWNER (global mod) shows in
                // every view including the owner's own; a mod you appointed
                // shows in your view; a deputy of an unrelated subtree is hidden.
                // Same map the conversation's author line uses (#451), so the
                // shield's visibility AND its tooltip stay identical across
                // the sidebar, the modal and the conversation.
                deputy_badge: deputy_badges.get(&member_id).cloned(),
                impersonation: impersonation_warning,
            };

            let mut parts = member_display_parts(&member_display);
            parts.avatar_hue = avatar_salt.as_ref().and_then(|salt| {
                crate::components::conversation::avatar::member_vk_bytes(
                    &room_state,
                    &room_owner,
                    member_id,
                )
                .map(|vk| crate::components::conversation::avatar::display_hue(salt, &vk))
            });
            all_members.push((parts, member_id));
        }

        // freenet/river#584: your own row goes to the top, so finding yourself
        // isn't a scroll-and-hunt in a large room. Everything below keeps its
        // tree order. With no known identity there is no own row to hoist, so
        // the list keeps its tree order unchanged.
        if let Some(self_member_id) = self_member_id {
            pin_self_to_top(&mut all_members, self_member_id);
        }

        Some(all_members)
    })();
    // The room's newcomers (provisional members, #1120): their own group after
    // the members. A newcomer has no member record, so the rows above never
    // include them.
    let newcomers = use_memo(move || {
        crate::util::signal_guard::anchor();
        let room_owner = CURRENT_ROOM.read().owner_key?;
        let Ok(rooms_read) = ROOMS.try_read() else {
            crate::util::signal_guard::schedule_nudge();
            return None;
        };
        let room_data = rooms_read.map.get(&room_owner)?;
        let latest_messages =
            newcomer_prompt::latest_visible_messages(&room_data.room_state.recent_messages);
        Some((
            room_owner,
            newcomer_rows(room_data, &room_owner, &latest_messages),
            latest_messages,
            invitation_builder::invite_disabled(room_data),
            backup_hint_for(room_data),
        ))
    })();
    // `None` while the room's state is still loading (or a read was
    // contended). "No matching members" must not show then.
    let members_loaded = members.is_some();
    let members = members.unwrap_or_default();
    let members_total = members.len();

    let needle = member_query.read().trim().to_lowercase();
    // `self_newcomer`: the reader is a newcomer here, so the room would refuse
    // an invitation of theirs (the Invite button is dimmed and says when it works).
    // `backup_hint`: the line under Back up identity, from what an export of
    // this room would do (`None` when the dialog's refusal says it all).
    let (newcomer_room, newcomer_list, latest_messages, self_newcomer, backup_hint) =
        match newcomers {
            Some((room, rows, latest, me, hint)) => (Some(room), rows, latest, me, hint),
            None => (None, Vec::new(), HashMap::new(), false, None),
        };
    // The "N newcomers waiting" prompt lists every newcomer, whatever the search.
    let waiting = newcomer_prompt::waiting_rows(&newcomer_list);
    let newcomer_list = filter_newcomer_rows(newcomer_list, &needle);
    let members: Vec<_> = members
        .into_iter()
        .filter(|(parts, _)| needle.is_empty() || parts.nickname.to_lowercase().contains(&needle))
        .collect();

    let handle_member_click = move |member_id| {
        crate::util::defer(move || {
            MEMBER_INFO_MODAL.with_mut(|signal| {
                signal.member = Some(member_id);
            });
        });
    };

    let search_open = *member_search_open.read();
    // Before the search filter: the room's member count, not the matches.
    let member_total = members_total;
    // A matching newcomer is a match: "No matching members" is for no row at all.
    let no_match =
        members_loaded && members.is_empty() && newcomer_list.is_empty() && !needle.is_empty();

    // If `MemberList` unmounts (e.g. `viewing_room` flips true) while either
    // `App`-scoped modal flag is open, clear both so `user_wait_dots` does not
    // stay suppressed with no modal on screen.
    use_drop(move || {
        crate::util::defer(move || {
            if invite_modal_active.try_peek().is_ok_and(|v| *v) {
                if let Ok(mut v) = invite_modal_active.try_write() {
                    *v = false;
                }
            }
            if export_modal_active.try_peek().is_ok_and(|v| *v) {
                if let Ok(mut v) = export_modal_active.try_write() {
                    *v = false;
                }
            }
        });
    });

    // Don't show members panel if no room is selected
    let has_room = CURRENT_ROOM.read().owner_key.is_some();
    if !has_room {
        if invite_modal_active.try_peek().is_ok_and(|v| *v)
            || export_modal_active.try_peek().is_ok_and(|v| *v)
        {
            crate::util::defer(move || {
                if let Ok(mut v) = invite_modal_active.try_write() {
                    *v = false;
                }
                if let Ok(mut v) = export_modal_active.try_write() {
                    *v = false;
                }
            });
        }
        return rsx! {};
    }

    rsx! {
        aside {
            // Stable hook for the connection-indicator regression tests
            // (freenet/river#274): the members rail is the PRE-FIX location
            // of the connection pill (Bug #5). Tests assert this rail
            // carries no indicator, anchoring on the testid instead of the
            // brittle visible text "Members".
            "data-testid": "members-rail",
            "aria-label": "Members",
            // The header's members toggle controls this panel.
            id: "members-rail",
            class: "w-full md:w-62 flex-shrink-0 bg-rail border-l border-border flex flex-col",
            // Header
            div { class: "pl-4 pr-2.5 py-3 border-b border-border flex-shrink-0",
                div { class: "flex items-center gap-2 min-h-9",
                    // Mobile back button
                    BackToChatButton {
                        class: "md:hidden p-1",
                        icon_size: 14,
                        testid: "members-back-to-chat-button",
                        current_room_badge: "members-current-room-unread-badge",
                    }
                    // The heading stays a heading for screen-reader
                    // navigation; the search control is the button inside it.
                    h2 { class: "flex-1 min-w-0",
                        button {
                            id: "member-search-toggle",
                            "data-testid": "member-search-toggle",
                            r#type: "button",
                            // `min-h-6`: a 24px target (WCAG 2.2) for a 20px line.
                            class: "w-full min-h-6 text-[14.5px] font-bold text-text flex items-center gap-2 text-left",
                            "aria-expanded": if search_open { "true" } else { "false" },
                            "aria-controls": "member-search-input",
                            onclick: move |_| {
                                crate::util::defer(move || {
                                    let Ok(open) = member_search_open.try_peek().map(|open| !*open) else {
                                        return;
                                    };
                                    crate::util::try_set(member_search_open, open);
                                    if !open {
                                        crate::util::try_set(member_query, String::new());
                                    }
                                });
                            },
                            span { class: "truncate", "Members" }
                            span { class: "text-xs font-medium text-text-muted tabular-nums", "{member_total}" }
                            span { class: "ml-auto flex-shrink-0 inline-flex p-1.5 rounded-lg text-text-muted hover:text-text hover:bg-surface",
                                {line_icon(SEARCH_ICON_PATH, 18)}
                            }
                        }
                    }
                }
                if search_open {
                    // 16px text so iOS does not zoom the page when the field
                    // is focused. The members panel is full width on a phone.
                    input {
                        id: "member-search-input",
                        "data-testid": "member-search-input",
                        class: "mt-2 w-full px-3 py-2 bg-surface border border-border rounded-xl text-base text-text",
                        r#type: "search",
                        placeholder: "Search members",
                        "aria-label": "Search members by name",
                        value: "{member_query}",
                        // `autofocus` only runs on the first page load. This
                        // field is mounted later, when the heading is clicked.
                        // `safe_spawn_local`, not `spawn_local`: see
                        // dioxus-signal-safety.md.
                        onmounted: move |cx| {
                            let element = cx.data();
                            crate::util::safe_spawn_local(async move {
                                let _ = element.set_focus(true).await;
                            });
                        },
                        // Written synchronously: the controlled-input exception
                        // in dioxus-signal-safety.md (a local signal bound to
                        // `value:`; deferring it would drop keystrokes).
                        oninput: move |evt| member_query.set(evt.value()),
                        onkeydown: move |evt: KeyboardEvent| {
                            if evt.key() != Key::Escape {
                                return;
                            }
                            evt.prevent_default();
                            crate::util::defer(move || {
                                crate::util::try_set(member_search_open, false);
                                crate::util::try_set(member_query, String::new());
                                focus_member_search_toggle();
                            });
                        },
                    }
                }
            }

            // Always in the DOM, so a screen reader is already watching it when
            // its text changes: a live region that appears together with its
            // message is often not announced.
            div {
                "data-testid": "member-search-status",
                role: "status",
                class: "sr-only",
                if no_match { "No matching members" }
            }

            // Newcomers waiting for a sponsor, for a reader who can sponsor
            // (freenet/river#1222). Above the list, so it is seen first.
            if let Some(room) = newcomer_room {
                newcomer_prompt::NewcomerPrompt {
                    room,
                    rows: waiting,
                    latest_messages,
                }
            }

            // Member list - scrollable independently
            ul {
                "data-testid": "member-list",
                class: "flex-1 px-2 py-2 space-y-0.5 overflow-y-auto min-h-0",
                if no_match {
                    li { class: "px-3 py-2 text-sm text-text-muted", "No matching members" }
                }
                for (parts, member_id) in members {
                    li {
                        key: "{member_id}",
                        // Stable per-member hook for automation (freenet/river#25).
                        // Entity-ID pattern: `member-item-{member_id}`.
                        "data-testid": "member-item-{member_id}",
                        // `truncate` used to sit on the BUTTON, which clipped
                        // the badge spans along with the name: a long enough
                        // nickname pushed the ⚠ (and its `title`/`aria-label`)
                        // out of view entirely. That is reachable well inside
                        // the nickname limit, because the sanitiser
                        // deliberately does NOT normalise `U+3000` IDEOGRAPHIC
                        // SPACE — `"Ian Clarke" + "\u{3000}".repeat(13) + "."`
                        // renders as `Ian Clarke…` with the warning clipped off.
                        //
                        // Now the row is a flex line: only the NAME truncates,
                        // and every badge is `flex-shrink-0` so it can never be
                        // clipped, whatever the name's length.
                        button {
                            class: "w-full text-left h-10 px-2 gap-2.5 rounded-lg text-[14px] text-text-secondary hover:text-text hover:bg-surface transition-colors flex items-center min-w-0",
                            title: "Member ID: {member_id}",
                            onclick: move |_| handle_member_click(member_id),
                            // Decorative: the row's own text names the member.
                            span {
                                "aria-hidden": "true",
                                class: format!(
                                    "msg-avatar member-avatar{}{}",
                                    if parts.avatar_hue.is_some() { " msg-avatar-hued" } else { "" },
                                    if parts.is_self { " msg-avatar-self" } else { "" },
                                ),
                                style: crate::components::conversation::avatar::avatar_style(parts.avatar_hue),
                                "{parts.initials}"
                            }
                            // Nickname rendered as a plain text node — attacker-controlled
                            // bytes from `MemberInfoV1.preferred_nickname` MUST NOT be
                            // routed through `dangerous_inner_html` (freenet/river#227).
                            span { "data-testid": "member-name", class: "truncate min-w-0", "{parts.nickname}" }
                            // Outside the truncating name, so a long name never
                            // clips the tag (freenet/river#1213).
                            if let Some(tag) = parts.id_tag.as_deref() {
                                span { class: "flex-shrink-0", {member_id_tag("member-list-id-tag", &parts.nickname, tag)} }
                            }
                            span { class: "inline-flex items-center gap-1.5 flex-shrink-0",
                            for tag in parts.tags {
                                span {
                                    // Addressable from a browser test — see
                                    // `MemberTag`. `title=` does not fire on
                                    // touch, so the badge's explanation is
                                    // unreachable on a phone and a spec is the
                                    // only thing that can check it renders at
                                    // all at narrow widths.
                                    "data-testid": "{tag.test_id}",
                                    role: "img",
                                    class: "member-icon flex-shrink-0 inline-flex items-center",
                                    title: "{tag.tooltip}",
                                    // The glyph alone means nothing to a
                                    // screen reader, and the deputy shield is
                                    // now a security-relevant signal.
                                    "aria-label": "{tag.tooltip}",
                                    {member_marker(tag.glyph)}
                                }
                            }
                            }
                        }
                    }
                }
                // Newcomers: joined without an invitation, limited until a member
                // sponsors them. Hidden when there are none.
                if !newcomer_list.is_empty() {
                    li {
                        "data-testid": "newcomers-group-heading",
                        class: "px-3 pt-3 pb-1 text-xs font-semibold uppercase tracking-wide text-text-muted flex items-center gap-2",
                        span { "Newcomers" }
                        span { class: "font-medium tabular-nums", "{newcomer_list.len()}" }
                    }
                }
                for row in newcomer_list {
                    li {
                        key: "newcomer-{row.id}",
                        "data-testid": "newcomer-item-{row.id}",
                        class: "w-full h-10 px-2 gap-2.5 rounded-lg text-[14px] text-text-secondary flex items-center min-w-0",
                        title: "Member ID: {row.id}",
                        span {
                            "aria-hidden": "true",
                            class: format!(
                                "msg-avatar member-avatar{}{}",
                                if row.hue.is_some() { " msg-avatar-hued" } else { "" },
                                if row.is_self { " msg-avatar-self" } else { "" },
                            ),
                            style: crate::components::conversation::avatar::avatar_style(row.hue),
                            "{row.initials}"
                        }
                        span { "data-testid": "newcomer-name", class: "truncate min-w-0", "{row.name}" }
                        if let Some(tag) = row.id_tag.as_deref() {
                            span { class: "flex-shrink-0", {member_id_tag("newcomer-id-tag", &row.name, tag)} }
                        }
                        span { class: "inline-flex items-center gap-1.5 flex-shrink-0",
                            if let Some(warning) = row.warning.as_ref() {
                                span {
                                    "data-testid": "newcomer-impersonation-warning",
                                    role: "img",
                                    class: "member-icon flex-shrink-0 inline-flex items-center",
                                    title: "{warning.tooltip()}",
                                    "aria-label": "{warning.tooltip()}",
                                    {member_marker(crate::util::confusable::WARNING_GLYPH)}
                                }
                            }
                            // The "new" marker; for a reader who can sponsor, the
                            // one-click Sponsor control (freenet/river#1222).
                            crate::components::conversation::newcomer_sponsor::NewcomerMarker {
                                testid: "newcomer-badge",
                                room: newcomer_room,
                                id: row.id,
                                name: crate::util::name_collision::tagged(&row.name, row.id_tag.as_deref()),
                                mode: row.sponsor_mode,
                            }
                            if row.is_self {
                                span { class: "text-[12.5px] text-text-muted", "you" }
                            }
                        }
                        if row.can_ban {
                            if let Some(room) = newcomer_room {
                                button {
                                    "data-testid": "newcomer-ban-button",
                                    r#type: "button",
                                    class: "ml-auto flex-shrink-0 px-2 py-1 text-xs font-medium text-danger hover:bg-surface rounded-lg",
                                    title: "Ban newcomer",
                                    // Tagged, so two newcomers sharing a name are
                                    // told apart here and in the dialog (#1213).
                                    "aria-label": "Ban newcomer {crate::util::name_collision::tagged(&row.name, row.id_tag.as_deref())}",
                                    onclick: {
                                        let (id, name) = (
                                            row.id,
                                            crate::util::name_collision::tagged(&row.name, row.id_tag.as_deref()),
                                        );
                                        move |_| {
                                            crate::components::conversation::newcomer_ban::request_ban(
                                                room,
                                                id,
                                                name.clone(),
                                            )
                                        }
                                    },
                                    "Ban"
                                }
                            }
                        }
                    }
                }
            }

            // Action buttons - fixed at bottom
            div { class: "px-3 pt-2.5 pb-3 flex-shrink-0 space-y-1.5",
                // Outlined, not a solid accent fill: the accent is kept for
                // your own name, links and counts.
                button {
                    "data-testid": "invite-member-button",
                    class: if self_newcomer {
                        "w-full h-[38px] flex items-center justify-center gap-2 px-3 bg-transparent text-text-muted text-[14px] font-medium rounded-xl border border-border opacity-60 cursor-not-allowed"
                    } else {
                        "w-full h-[38px] flex items-center justify-center gap-2 px-3 bg-transparent hover:bg-surface text-text text-[14px] font-medium rounded-xl border border-border-hover transition-colors"
                    },
                    // A newcomer's invitation would never be accepted, so the
                    // button is disabled and the hint below says when it works.
                    disabled: self_newcomer,
                    title: if self_newcomer { Some(invitation_builder::INVITE_AFTER_SPONSOR) } else { None },
                    "aria-describedby": if self_newcomer { Some("invite-newcomer-hint") } else { None },
                    // Deferred: wait-dot hosts read this shared LocalModals signal too.
                    onclick: move |_| {
                        if self_newcomer {
                            return;
                        }
                        crate::util::defer(move || {
                            if let Ok(mut v) = invite_modal_active.try_write() {
                                *v = true;
                            }
                        })
                    },
                    {line_icon(INVITE_ICON_PATH, 18)}
                    span { "Invite someone" }
                }
                if self_newcomer {
                    p {
                        id: "invite-newcomer-hint",
                        "data-testid": "invite-member-newcomer-hint",
                        class: "px-2 text-center text-xs text-text-muted",
                        "{invitation_builder::INVITE_AFTER_SPONSOR}"
                    }
                }
                // The "Direct Messages" button used to live here, but
                // zorolin (#244 feedback, 2026-05-16) and Ian agreed it
                // belonged in the left rail next to Rooms — that's where
                // it now lives via `DmRailSection`. Per-room and
                // cross-room DM discovery are both surfaced there.
                // Quiet and secondary, below the invite.
                button {
                    "data-testid": "export-id-button",
                    title: BACKUP_IDENTITY_TOOLTIP,
                    class: "w-full flex items-center justify-center gap-1.5 px-2 py-1 text-text-muted hover:text-text text-xs font-medium rounded-lg transition-colors",
                    // Deferred: wait-dot hosts read this shared LocalModals signal too.
                    onclick: move |_| {
                        crate::util::defer(move || {
                            if let Ok(mut v) = export_modal_active.try_write() {
                                *v = true;
                            }
                        })
                    },
                    {line_icon(EXPORT_ICON_PATH, 13)}
                    span { "Back up identity" }
                }
                if let Some(hint) = backup_hint {
                    p {
                        "data-testid": "backup-identity-hint",
                        class: "px-2 text-center text-xs text-text-muted",
                        "{hint}"
                    }
                }
            }

            // Connection status indicator is rendered by `RoomList` so it
            // remains visible even when no room is selected (Bug #5,
            // 2026-05-17). RoomList is the always-rendered left rail; the
            // member panel returns empty when `CURRENT_ROOM` is None, which
            // previously hid the indicator from first-time / invite-flow
            // users with no rooms yet.
        }
        InviteMemberModal {
            is_active: invite_modal_active
        }
        ExportIdentityModal {
            is_active: export_modal_active
        }
    }
}

/// The tooltip of the Back up identity button.
const BACKUP_IDENTITY_TOOLTIP: &str =
    "Save a backup of your identity for this room. It contains your private key, so keep it safe.";

/// Under Back up identity, for a member whose identity can be exported.
pub(crate) const BACKUP_HINT_MEMBER: &str = "Your identity for this room is kept in your Freenet node. Back it up to keep posting as yourself on a new device.";

/// Under Back up identity, for a newcomer (an export is refused until a member
/// sponsors them).
pub(crate) const BACKUP_HINT_NEWCOMER: &str =
    "You can back up your identity once a member sponsors you.";

/// What the dialog says above the token: what the backup is for, what happens
/// without it, and that making it changes nothing.
pub(crate) const BACKUP_EXPLAINER: &str = "This backup is for this room only. Copy the token and import it in another River client (UI or riverctl) to keep posting as the same member, on a new device or if your node's data is lost. Without it you would join again as a new member, and your earlier messages may show under your old identity, as a different member. Making a backup does not sign you out.";

/// Below the token, or below the reason there is none: every room at once is a copy of the
/// node's data folder, which needs no token (freenet/river#1247). The desktop app repeats these
/// three word for word (`apps/river-app/src/chat/identity.rs`).
const ALL_ROOMS_BACKUP: &str =
    "To back up every room at once, copy your Freenet node's data folder.";
const ALL_ROOMS_BACKUP_LINK: &str = "How to back up everything";
const ALL_ROOMS_BACKUP_URL: &str = "https://freenet.org/configuration/#back-up-and-restore";

/// The hint under the Back up identity button for `room_data`, from what an
/// export of it would do: a token gets the member hint, a newcomer's refusal
/// gets the newcomer hint, any other refusal (banned, no key stored) gets
/// nothing, since the dialog gives the reason.
pub(crate) fn backup_hint_for(room_data: &crate::room_data::RoomData) -> Option<&'static str> {
    match export_identity(room_data) {
        ExportOutcome::Token(_) => Some(BACKUP_HINT_MEMBER),
        ExportOutcome::Refused(ExportRefusal::Newcomer | ExportRefusal::PrunedNewcomer) => {
            Some(BACKUP_HINT_NEWCOMER)
        }
        ExportOutcome::Refused(_) => None,
    }
}

/// What Back up identity can offer for a room: the token, or why there is none.
/// `Debug` never shows the token: it is the private key.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ExportOutcome {
    /// The armored identity token. It is the private key.
    Token(String),
    /// No token can be made. The dialog says why and offers nothing to copy.
    Refused(ExportRefusal),
}

impl std::fmt::Debug for ExportOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportOutcome::Token(_) => f.write_str("Token(<hidden>)"),
            ExportOutcome::Refused(why) => f.debug_tuple("Refused").field(why).finish(),
        }
    }
}

/// Why Back up identity has no token for a room (freenet/river#1218).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportRefusal {
    /// The room's signing key is kept elsewhere, and the token is that key.
    NoSigningKey,
    /// Joined an open room without an invitation and not yet sponsored, and
    /// the room still holds their entry. A token carries a signed membership
    /// record, which a newcomer does not have, so there is nothing to export
    /// until a member sponsors them.
    Newcomer,
    /// A newcomer the room has pushed out (#975): their entry is gone, so
    /// members cannot see them to sponsor them until they send a message.
    PrunedNewcomer,
    /// No membership record for this identity can be found for the room.
    NoMembership,
}

impl ExportRefusal {
    pub(crate) fn message(self) -> &'static str {
        match self {
            ExportRefusal::NoSigningKey => {
                "Cannot export: the signing key for this room is not stored here."
            }
            ExportRefusal::Newcomer => {
                "You joined this room without an invitation, so you are a newcomer here. \
                 You can back up your identity once a member sponsors you."
            }
            ExportRefusal::PrunedNewcomer => {
                "You joined this room without an invitation. Send a message so members \
                 can see you; once a member sponsors you, you can back up your identity."
            }
            ExportRefusal::NoMembership => {
                "Cannot export: this room does not list you as a member right now."
            }
        }
    }
}

/// The membership record (and its invite chain) of the identity `self_sk` in
/// `room_data`, resolved as [`export_identity`] documents.
fn membership_record(
    room_data: &crate::room_data::RoomData,
    self_sk: &SigningKey,
) -> Option<(AuthorizedMember, Vec<AuthorizedMember>)> {
    let owner_key = room_data.owner_vk;
    let verifying_key = self_sk.verifying_key();
    if let Some(am) = &room_data.self_authorized_member {
        return Some((am.clone(), room_data.invite_chain.clone()));
    }
    if verifying_key == owner_key {
        let owner_id = MemberId::from(&owner_key);
        let member = river_core::room_state::member::Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: owner_key,
        };
        return Some((AuthorizedMember::new(member, self_sk), vec![]));
    }
    let members = &room_data.room_state.members;
    let listed = members
        .members
        .iter()
        .find(|m| m.member.member_vk == verifying_key)?;
    let params = ChatRoomParametersV1 { owner: owner_key };
    let chain = members.get_invite_chain(listed, &params).ok()?;
    Some((listed.clone(), chain))
}

/// Build the Back up identity token for `room_data`, or say why there is none.
///
/// Pure (no signal access) so the decision is unit-testable. The exportable
/// membership record is resolved in this order:
/// 1. the cached `self_authorized_member` (with its stored invite chain),
/// 2. for the owner, a self-signed record,
/// 3. otherwise the record and a valid invite chain from the room state (an
///    export with a broken chain would fail validation on import).
///
/// A newcomer (`RoomData::is_self_newcomer`: admitted by proof of work and not
/// sponsored, whether the room still holds their entry or pushed it out) has
/// none of these, and `IdentityExport` cannot carry a newcomer's admission, so
/// those cases get their own refusals rather than the generic one. A banned
/// newcomer gets the generic one, as in the desktop app and riverctl.
pub(crate) fn export_identity(room_data: &crate::room_data::RoomData) -> ExportOutcome {
    let owner_key = room_data.owner_vk;
    // An identity export IS the private key, so a room whose blob keeps the
    // key elsewhere has nothing to export.
    let Some(self_sk) = room_data.signing_key().cloned() else {
        return ExportOutcome::Refused(ExportRefusal::NoSigningKey);
    };
    let verifying_key = self_sk.verifying_key();
    let resolved = membership_record(room_data, &self_sk);

    let Some((authorized_member, invite_chain)) = resolved else {
        // A banned newcomer (a member ban, or a newcomer ban in `provisional`)
        // is told what the desktop app and riverctl tell them: the room does
        // not list them. Waiting for a sponsor would not help.
        let self_id = MemberId::from(&verifying_key);
        let banned = room_data.is_self_enforced_banned()
            || room_data
                .room_state
                .provisional
                .bans
                .iter()
                .any(|b| b.ban.target == self_id);
        return ExportOutcome::Refused(if banned || !room_data.is_self_newcomer() {
            ExportRefusal::NoMembership
        } else if room_data.is_self_provisional() {
            ExportRefusal::Newcomer
        } else {
            ExportRefusal::PrunedNewcomer
        });
    };

    // Room name for inclusion in export (None if encrypted and undecryptable).
    let sealed_name = &room_data
        .room_state
        .configuration
        .configuration
        .display
        .name;
    let room_name = unseal_bytes_with_secrets(sealed_name, &room_data.secrets)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string());

    // Look up member_info from cached or current state. Routed through
    // `canonical` (highest member_info_rank: version, then signature digest),
    // not a version-only `max_by_key`, so a same-version duplicate can't export
    // the losing record (freenet/river#411 round 8).
    let member_info = room_data.self_member_info.clone().or_else(|| {
        let member_id = MemberId::from(&verifying_key);
        room_data
            .room_state
            .member_info
            .canonical(member_id)
            .cloned()
    });

    let export = IdentityExport {
        room_owner: owner_key,
        signing_key: self_sk,
        authorized_member,
        invite_chain,
        member_info,
        room_name,
        // Carry the chosen nickname in plaintext so an export taken before the
        // private-room join-heal sealed `member_info` doesn't lose it on
        // re-import (freenet/river#298).
        self_nickname: room_data.self_nickname.clone(),
        // Carry the invitation-carried room secrets so a non-owner of a
        // private room keeps the secret across a device migration and can
        // still forward useful `room_secrets` via new invitations
        // (freenet/river#306). Empty for public rooms and for owners.
        // `IdentityExport` keeps a `HashMap` (it lives in river-core, which is
        // published — bumping it would force a contract migration), so
        // convert at the boundary rather than changing the shared type.
        invitation_secrets: room_data
            .invitation_secrets
            .iter()
            .map(|(k, v)| (*k, *v))
            .collect(),
    };
    ExportOutcome::Token(export.to_armored_string())
}

#[component]
fn ExportIdentityModal(is_active: Signal<bool>) -> Element {
    const COPY_BUTTON_DEFAULT: &str = "Copy to Clipboard";
    // `None` until the token (or the reason there is none) is worked out.
    // Only `ExportOutcome::Token` ever renders a token field or Copy, so an
    // error sentence can never be copied as if it were a token
    // (freenet/river#1218).
    let mut outcome = use_signal(|| None::<ExportOutcome>);
    // Label flips to "Copied!" on click and is reset by the close-side effect
    // below so reopening always starts on the default label.
    let mut copy_button_text = use_signal(|| COPY_BUTTON_DEFAULT.to_string());

    // Reset modal state whenever the modal is dismissed, regardless of which
    // close path the user took (backdrop click, Close button, or any future
    // path like an X icon or Escape key handler).
    use_effect(move || {
        if !*is_active.read() {
            outcome.set(None);
            copy_button_text.set(COPY_BUTTON_DEFAULT.to_string());
        }
    });

    // Generate the export token when modal opens
    use_effect(move || {
        if *is_active.read() {
            // freenet/river#559: anchor before the fallible ROOMS read below.
            // `is_active` and `CURRENT_ROOM` are both read infallibly first,
            // so a contended pass degrades rather than latches — but anchor
            // and nudge anyway for the same reason as the `use_memo` sites
            // this mirrors (freenet/river#555): consistency, and so a
            // contended pass retries promptly instead of waiting on an
            // unrelated `is_active`/`CURRENT_ROOM` change.
            crate::util::signal_guard::anchor();
            let room_owner = CURRENT_ROOM.read().owner_key;
            if let Some(owner_key) = room_owner {
                let Ok(rooms_read) = ROOMS.try_read() else {
                    crate::util::signal_guard::schedule_nudge();
                    return;
                };
                if let Some(room_data) = rooms_read.map.get(&owner_key) {
                    outcome.set(Some(export_identity(room_data)));
                }
            }
        }
    });

    let on_close_export = use_callback(move |_| {
        crate::util::defer(move || {
            if let Ok(mut v) = is_active.try_write() {
                *v = false;
            }
        });
    });

    if !*is_active.read() {
        return rsx! {};
    }

    let current = outcome.read().clone();
    let token_text = match &current {
        Some(ExportOutcome::Token(token)) => Some(token.clone()),
        _ => None,
    };
    let has_token = token_text.is_some();
    let refusal = match &current {
        Some(ExportOutcome::Refused(why)) => Some(*why),
        _ => None,
    };
    let refusal_testid = match refusal {
        Some(ExportRefusal::Newcomer | ExportRefusal::PrunedNewcomer) => "export-identity-newcomer",
        _ => "export-identity-refused",
    };

    let handle_copy = move |_| {
        // Copies only a real token: the button is not rendered otherwise.
        if let Some(ExportOutcome::Token(text)) = &*outcome.read() {
            crate::util::copy_to_clipboard(text);
        }
        copy_button_text.set("Copied!".to_string());
    };

    rsx! {
        div {
            class: "fixed inset-0 bg-black/50 flex items-center justify-center z-50",
            onclick: move |_| on_close_export.call(()),
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "export-identity-modal".to_string(),
                on_close: Some(on_close_export),
            }
            div {
                id: "export-identity-modal",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "export-identity-modal-title",
                tabindex: "-1",
                class: "bg-panel border border-border rounded-xl shadow-lg p-6 max-w-xl w-full mx-4",
                onclick: move |e| e.stop_propagation(),
                h3 {
                    id: "export-identity-modal-title",
                    class: "text-[16px] font-semibold text-text mb-4",
                    "Back up identity"
                }
                if let Some(token_text) = token_text {
                    p {
                        "data-testid": "export-identity-explainer",
                        class: "text-[13px] text-text-muted mb-3",
                        "{BACKUP_EXPLAINER}"
                    }
                    p { class: "text-[13px] text-text font-medium mb-3 px-3 py-2 rounded-lg bg-warning-bg border-l-[3px] border-warning",
                        "⚠ This token contains your private key. Treat it like a password and do not share it publicly."
                    }
                    textarea {
                        "data-testid": "export-identity-token",
                        "aria-label": "Exported identity token",
                        class: "w-full h-40 bg-surface border border-border rounded-xl p-3 text-xs font-mono text-text resize-none",
                        readonly: true,
                        value: "{token_text}",
                    }
                } else if let Some(why) = refusal {
                    p {
                        "data-testid": refusal_testid,
                        class: "text-[13px] text-text mb-3",
                        "{why.message()}"
                    }
                }
                p {
                    "data-testid": "export-identity-all-rooms",
                    class: "text-[13px] text-text-muted mt-3",
                    "{ALL_ROOMS_BACKUP} "
                    a {
                        class: "text-accent hover:underline",
                        href: ALL_ROOMS_BACKUP_URL,
                        target: "_blank",
                        rel: "noopener noreferrer",
                        "{ALL_ROOMS_BACKUP_LINK}"
                    }
                }
                div { class: "flex justify-end gap-3 mt-4",
                    button {
                        class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                        onclick: move |_| on_close_export.call(()),
                        "Close"
                    }
                    if has_token {
                        button {
                            "data-testid": "export-identity-copy",
                            class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] font-medium rounded-lg transition-colors",
                            onclick: handle_copy,
                            "{copy_button_text}"
                        }
                    }
                }
            }
        }
    }
}

// BEGIN identity token check (freenet/river#1218). Kept byte-identical in
// ui/src/components/members.rs, apps/river-app/src/rooms/identity.rs and
// cli/src/commands/identity.rs: river-ui's
// `the_token_check_is_identical_in_the_web_ui_desktop_app_and_riverctl` test
// compares the three. It is not in river-core because that crate is compiled
// into the room contract and chat delegate, and riverctl pins its published
// version.

/// The words of a token's first and last lines (`-----BEGIN RIVER IDENTITY-----`
/// and `-----END RIVER IDENTITY-----`) without the spaces and dashes. Neither can
/// be part of the identity itself: base58 has no capital I.
const TOKEN_BEGIN_WORDS: &str = "BEGINRIVERIDENTITY";
const TOKEN_END_WORDS: &str = "ENDRIVERIDENTITY";

/// What import says when nothing was pasted.
pub const NO_IDENTITY_TOKEN: &str = "Paste an identity token.";

/// What import says about a token's first and last lines with no identity
/// between them.
pub const EMPTY_IDENTITY_TOKEN: &str = "There is nothing between the BEGIN and END lines. \
     Copy the whole token and try again.";

/// What import says about pasted text that is not an identity token, instead
/// of the decoder's Base58 error.
pub const NOT_AN_IDENTITY_TOKEN: &str = "This is not a River identity token. \
     A token starts with the line -----BEGIN RIVER IDENTITY-----.";

/// The base58 alphabet the token is encoded with (bs58's default, the Bitcoin
/// alphabet).
pub const BASE58_ALPHABET: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// The fewest characters a token pasted without its armor lines may have. The
/// smallest real token (an owner's, with no invite chain, name or nickname) is
/// several hundred, so this only keeps a short word that happens to be all
/// base58, such as "Thanks", from being taken for a token.
pub const MIN_BARE_TOKEN_LEN: usize = 100;

/// White space, and the characters that take no space on screen: a soft hyphen,
/// zero-width spaces and joiners, direction marks, and the byte order mark
/// Notepad writes at the start of a saved file.
fn is_blank(c: char) -> bool {
    c.is_whitespace()
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// A hyphen, or one of the longer dashes an app may turn hyphens into.
fn is_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2010}'..='\u{2015}' | '\u{2212}')
}

/// `text` without the characters that cannot be part of an identity: blanks and
/// dashes. Base58 has neither.
fn squeezed(text: &str) -> String {
    text.chars()
        .filter(|&c| !is_blank(c) && !is_dash(c))
        .collect()
}

/// The base58 text of a pasted token: what follows the BEGIN marker, up to the
/// END marker. Either marker may be missing.
///
/// The markers are found by their words, not by line, because a notes or chat
/// app can put the whole token on one line. Text with two BEGIN markers is
/// returned whole, which does not decode: it is not for us to pick a token.
fn identity_token_body(pasted: &str) -> String {
    let text = squeezed(pasted);
    if text.matches(TOKEN_BEGIN_WORDS).count() > 1 {
        return text;
    }
    let after = text
        .split_once(TOKEN_BEGIN_WORDS)
        .map_or(text.as_str(), |(_, after)| after);
    after
        .split_once(TOKEN_END_WORDS)
        .map_or(after, |(body, _)| body)
        .to_string()
}

/// Whether a line of the text starts with the BEGIN marker.
fn has_begin_line(pasted: &str) -> bool {
    pasted
        .lines()
        .any(|line| squeezed(line).starts_with(TOKEN_BEGIN_WORDS))
}

/// Whether text is all base58 and long enough to be a token's body.
fn is_bare_token(text: &str) -> bool {
    text.len() >= MIN_BARE_TOKEN_LEN && text.chars().all(|c| BASE58_ALPHABET.contains(c))
}

/// Whether pasted text could be an identity token, so is worth handing to the
/// decoder.
///
/// Text with a line that starts with the BEGIN marker always could. So could
/// text whose body ([`identity_token_body`]) is all base58 and at least
/// [`MIN_BARE_TOKEN_LEN`] long, such as a token pasted without its armor lines.
/// Anything else (a sentence, such as an old Export error copied by mistake) is
/// not a token.
pub fn could_be_identity_token(pasted: &str) -> bool {
    has_begin_line(pasted) || is_bare_token(&identity_token_body(pasted))
}

/// The text to hand to the decoder for a pasted token, or what import says when
/// there is no token in it. Every client reads a token through this.
///
/// Text the decoder takes as it is goes to it as it is. The decoder drops every
/// line that starts with `-----`, so for a token on one line it would drop all
/// of it; that token's body is found here ([`identity_token_body`]). The
/// decoder checks the keys and signatures either way.
pub fn identity_token_payload(pasted: &str) -> Result<String, &'static str> {
    if pasted.chars().all(is_blank) {
        return Err(NO_IDENTITY_TOKEN);
    }
    let whole = pasted.trim_matches(is_blank);
    if IdentityExport::from_armored_string(whole).is_ok() {
        return Ok(whole.to_string());
    }
    let body = identity_token_body(whole);
    if is_bare_token(&body) {
        return Ok(body);
    }
    let begins = has_begin_line(whole);
    if body.is_empty() && (begins || squeezed(whole) == TOKEN_END_WORDS) {
        return Err(EMPTY_IDENTITY_TOKEN);
    }
    if !begins {
        return Err(NOT_AN_IDENTITY_TOKEN);
    }
    // A damaged token. The decoder says what is wrong with it, from the whole
    // text unless it would drop every line of that and call it empty.
    let kept = whole
        .lines()
        .any(|line| !line.trim().is_empty() && !line.trim().starts_with("-----"));
    Ok(if kept { whole.to_string() } else { body })
}
// END identity token check

/// Read and check the text in the Import ID box. The error is what the dialog
/// says.
fn parse_pasted_token(pasted: &str) -> Result<IdentityExport, String> {
    let payload = identity_token_payload(pasted)?;
    IdentityExport::from_armored_string(&payload).map_err(|e| format!("Invalid token: {}", e))
}

/// Whether a room identity is already stored for `owner_key`.
///
/// When true, importing a fresh identity for that room would REPLACE the
/// stored one, losing access to the current signing key unless it was
/// exported first. The import flow therefore prompts for confirmation
/// rather than refusing outright (freenet/river#414). Pure — no signal
/// access — so the decision is unit-testable.
fn import_room_identity_exists(rooms: &crate::room_data::Rooms, owner_key: &VerifyingKey) -> bool {
    rooms.map.contains_key(owner_key)
}

/// Resolve which identity a Replace-confirm imports.
///
/// It MUST be the `snapshot` captured when the overwrite warning was shown.
/// The `_live_token` (the current, still-editable textarea contents) is
/// deliberately IGNORED so that editing the token after the warning appears
/// cannot redirect the overwrite to a different room (freenet/river#414):
/// otherwise a room-A warning followed by pasting room-B's token and clicking
/// Replace would overwrite room B without ever confirming THAT replacement.
/// Returns `None` when there is no pending snapshot (nothing to confirm).
fn resolve_confirmed_import(
    snapshot: Option<IdentityExport>,
    _live_token: &str,
) -> Option<IdentityExport> {
    snapshot
}

/// Build the [`RoomData`](crate::room_data::RoomData) for a **brand-new**
/// imported room (one this client has never seen).
///
/// Pure (no signal access) so it is unit-testable. The room state starts
/// empty (`is_awaiting_initial_sync()`), so the synchronizer takes the
/// GET-first path and fills it from the network. This is used ONLY for the
/// new-room path; an OVERWRITE of an existing room instead swaps the identity
/// in place via [`swap_room_identity_in_place`] and KEEPS the room's state
/// (room state is identity-independent — freenet/river#414 redesign).
fn build_imported_room_data(export: IdentityExport) -> crate::room_data::RoomData {
    let owner_key = export.room_owner;

    // Compute contract key from owner key + current WASM
    let params = ChatRoomParametersV1 { owner: owner_key };
    let params_bytes = to_cbor_vec(&params);
    let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
    let contract_key =
        ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);

    // Create RoomData from the import, using room name from export if available
    let mut initial_state = river_core::room_state::ChatRoomStateV1::default();
    if let Some(ref name) = export.room_name {
        initial_state.configuration.configuration.display =
            river_core::room_state::privacy::RoomDisplayMetadata::public(name.clone(), None);
    }
    crate::room_data::RoomData {
        owner_vk: owner_key,
        room_state: initial_state, // Will be fully populated on sync
        self_sk: Some(export.signing_key),
        self_vk: None,
        contract_key,
        last_read_message_id: None,
        secrets: HashMap::new(),
        current_secret_version: None,
        last_secret_rotation: None,
        key_migrated_to_delegate: false,
        self_authorized_member: Some(export.authorized_member),
        invite_chain: export.invite_chain,
        self_member_info: export.member_info,
        // Imported room: the heal prefers `self_member_info` from the export
        // when present. If the export pre-dates the member_info seal (a
        // private-room identity exported before the join's self-heal ran)
        // `export.member_info` is `None`, but the export still carries the
        // chosen nickname in `self_nickname`, so the heal restores it instead
        // of minting a generated default (freenet/river#298).
        self_nickname: export.self_nickname,
        previous_contract_key: None,
        rekey_merge: Default::default(),
        own_purges: Default::default(),
        read_ahead: Default::default(),
        // Restore the invitation-carried room secrets so a non-owner of a
        // private room keeps the secret across a device migration
        // (freenet/river#306). Folded into the `#[serde(skip)]` `secrets` map
        // by `repopulate_secrets_from_state` on the next sync. Empty for
        // public rooms, owners, and pre-#306 exports.
        invitation_secrets: export.invitation_secrets.into_iter().collect(),
    }
}

/// COMPILE-TIME CLASSIFICATION PIN (Fable architectural review): the exhaustive
/// destructure below has NO `..`, so ADDING A FIELD to `RoomData` FAILS
/// COMPILATION here until a maintainer classifies its identity-overwrite verb in
/// [`swap_room_identity_in_place`]. This is the forcing function that prevents
/// the field-clobber class of bugs (a new field silently kept/defaulted without a
/// decision). Verb table — KEEP / REPLACE / MERGE-same-key / CLEAR+RECOMPUTE:
///
/// ```text
/// owner_vk                KEEP (the room owner; identity-independent)
/// room_state              KEEP (identity-independent shared contract state)
/// self_sk                 REPLACE (the imported identity)
/// self_vk                 REPLACE (derived from self_sk; paired with it)
/// contract_key            KEEP (owner+WASM derived)
/// last_read_message_id    KEEP (local read-tracking preference)
/// secrets                 CLEAR+RECOMPUTE different-key (repopulate_secrets_from_state) / KEEP same-key
/// current_secret_version  CLEAR+RECOMPUTE different-key / KEEP same-key
/// last_secret_rotation    CLEAR different-key / KEEP same-key
/// key_migrated_to_delegate REPLACE (false — the new key isn't migrated yet)
/// self_authorized_member  \ REPLACE different-key / MERGE-keep-if-absent same-key
/// invite_chain            / (paired coherent unit)
/// self_member_info        REPLACE different-key / MERGE-keep-newer same-key
/// self_nickname           REPLACE different-key / MERGE-keep-if-absent same-key
/// previous_contract_key   KEEP (room-scoped #292 migration pointer)
/// rekey_merge             KEEP (room-scoped #769 re-key merge marker)
/// own_purges              KEEP (keyed by the recipient id each purge was signed as)
/// invitation_secrets      REPLACE different-key / MERGE-union(existing wins) same-key
/// ```
#[allow(dead_code)]
fn _room_data_swap_classification(rd: crate::room_data::RoomData) {
    let crate::room_data::RoomData {
        owner_vk: _,
        room_state: _,
        self_sk: _,
        self_vk: _,
        contract_key: _,
        last_read_message_id: _,
        secrets: _,
        current_secret_version: _,
        last_secret_rotation: _,
        key_migrated_to_delegate: _,
        self_authorized_member: _,
        invite_chain: _,
        self_member_info: _,
        self_nickname: _,
        previous_contract_key: _,
        rekey_merge: _,
        own_purges: _,
        read_ahead: _, // this session only
        invitation_secrets: _,
    } = rd;
}

/// Merge two optional `AuthorizedMemberInfo` records, keeping the HIGHER-version
/// one (a same-key re-import must not let a stale token clobber a newer local
/// member_info; an absent incoming keeps local). Ties keep `local`.
fn merge_keep_newer_member_info(
    local: Option<river_core::room_state::member_info::AuthorizedMemberInfo>,
    incoming: Option<river_core::room_state::member_info::AuthorizedMemberInfo>,
) -> Option<river_core::room_state::member_info::AuthorizedMemberInfo> {
    match (local, incoming) {
        (Some(l), Some(i)) => {
            if i.member_info.version > l.member_info.version {
                Some(i)
            } else {
                Some(l)
            }
        }
        (Some(l), None) => Some(l),
        (None, i) => i,
    }
}

/// Swap a room's identity IN PLACE for an imported one, **keeping the existing
/// `room_state`** (freenet/river#414 redesign).
///
/// Room state is identity-independent: it is shared contract state fetched by
/// the room's contract key, the same for every member. Only `self_sk` (and the
/// membership proof it signs) is identity-specific. So an overwrite must NOT
/// rebuild the room from an empty `ChatRoomStateV1::default()` and re-fetch —
/// that empty-rebuild was the root of the sync-reset / stale-load / bogus-delta
/// cluster. Instead we replace the identity-specific fields from the export and
/// keep `room_state`, `contract_key`, `previous_contract_key`, and the local
/// `last_read_message_id`.
///
/// Ordering matters: `self_sk` is set BEFORE `repopulate_secrets_from_state`,
/// which decrypts the owner-signed `encrypted_secrets` blobs addressed to *this
/// member* — a local recompute against the kept state, no network fetch.
///
/// An overwrite may hand the room to a DIFFERENT identity, so we must NOT carry
/// the OLD identity's decrypt access forward (Codex round-6 P1-2): the old
/// identity's in-memory decrypted `secrets` (plus `current_secret_version` /
/// `last_secret_rotation`) are cleared, and the invitation-carried secrets are
/// REPLACED with the new identity's (not unioned — an A-only version B has no
/// contract blob for must not remain readable). `repopulate_secrets_from_state`
/// then rebuilds only what the NEW identity can actually decrypt from the kept
/// state, and `rebuild_private_actions_state` re-derives the edit/reaction
/// action cache under the new identity's (possibly narrower) secret access.
///
/// Returns whether the signing key actually changed (drives the DM-cache
/// prune). Pure (no signals) so the overwrite is unit-testable.
fn swap_room_identity_in_place(
    existing: &mut crate::room_data::RoomData,
    export: IdentityExport,
) -> bool {
    // Compare IDENTITIES, not the stored `Option<SigningKey>`. `self_sk` may now
    // be absent (a blob written by a River that keeps the private key
    // elsewhere), and the two cases that absence covers must NOT be conflated:
    //
    // * `self_vk` still records WHICH identity this room is. Re-importing that
    //   same identity is not a swap — the room's decrypt access is unchanged —
    //   so the same-key merge branch is correct, and a naive
    //   `Some(export.signing_key) != existing.self_sk` would have wrongly
    //   cleared the kept secrets and clobbered richer local metadata.
    // * Neither half stored means the identity was UNKNOWN, which the
    //   comparison below correctly reports as a change: we are gaining an
    //   identity we did not have.
    //
    // `self_vk` is REPLACE-paired-with-`self_sk` in the classification table
    // above, so both halves are written together, unconditionally, and can
    // never drift apart.
    let imported_vk = export.signing_key.verifying_key();
    let key_changed = existing.self_verifying_key() != Some(imported_vk);
    existing.self_sk = Some(export.signing_key);
    existing.self_vk = Some(imported_vk);

    if key_changed {
        // DIFFERENT identity (a genuine swap): REPLACE all identity metadata with
        // the imported one's, and do NOT carry the OLD identity's decrypt access
        // forward. Clear the in-memory decrypted secrets and the derived version
        // pointers (`#[serde(skip)]` runtime caches, rebuilt below), and REPLACE
        // the invitation-carried secrets — so an A-only version B has no contract
        // blob for cannot remain readable by B (Codex round-6 P1-2).
        existing.self_authorized_member = Some(export.authorized_member);
        existing.invite_chain = export.invite_chain;
        existing.self_member_info = export.member_info;
        existing.self_nickname = export.self_nickname;
        existing.secrets.clear();
        existing.current_secret_version = None;
        existing.last_secret_rotation = None;
        existing.invitation_secrets = export.invitation_secrets.into_iter().collect();
    } else {
        // SAME identity re-import (the user re-importing their OWN token, e.g. a
        // legacy/stale one). A backward-compat decode of an old token yields
        // ABSENT/EMPTY optional fields; blindly assigning them would ERASE richer
        // local state. GENERAL RULE (Codex round-7/8): for EVERY field the token
        // may carry absent/stale, RETAIN the existing local value when the
        // incoming one is `None`/empty, and never replace a NEWER cached record
        // with a STALER one. Applied to every identity-metadata field:
        //
        // - membership proof (`self_authorized_member` + `invite_chain`) is a
        //   coherent UNIT (the chain validates the member), so keep them TOGETHER:
        //   adopt the token's pair only when the local membership proof is absent;
        //   CROSS-REF: the CLI counterpart
        //   (cli/src/storage.rs `import_room_atomic`) gates the equivalent step on
        //   the TOKEN's chain being empty, not the LOCAL proof being absent — the
        //   two conditions differ DELIBERATELY; do NOT harmonize them into one rule.
        if existing.self_authorized_member.is_none() {
            existing.self_authorized_member = Some(export.authorized_member);
            existing.invite_chain = export.invite_chain;
        }
        // - `self_member_info`: keep the higher-version record (a stale token must
        //   not clobber a newer local member_info; absent token keeps local);
        existing.self_member_info =
            merge_keep_newer_member_info(existing.self_member_info.take(), export.member_info);
        // - `self_nickname`: a present token value is a deliberate choice; an
        //   absent one must NOT erase the locally-chosen nickname (else a later
        //   inactivity prune + rejoin would publish a generated default);
        if export.self_nickname.is_some() {
            existing.self_nickname = export.self_nickname;
        }
        // - `invitation_secrets`: MERGE (existing wins) — the token may be empty
        //   and the local map can be the ONLY copy of a private room's key, so
        //   wiping it would make history permanently unreadable (Codex round-7).
        for (version, secret) in export.invitation_secrets {
            existing.invitation_secrets.entry(version).or_insert(secret);
        }
        // - decrypted caches (`secrets`/`current_secret_version`/
        //   `last_secret_rotation`) are PRESERVED (not cleared) — same identity,
        //   same decrypt access.
    }

    // The (re)imported key has not been stored in the delegate yet.
    existing.key_migrated_to_delegate = false;
    // Recompute the in-memory decrypted secrets from the KEPT room_state — local,
    // no network fetch — then re-derive the action cache (edits/deletes/reactions)
    // under those secrets. For a same-key re-import this only tops up (repopulate
    // never overwrites an existing decrypted version); for a genuine swap it
    // rebuilds exactly what the new identity can decrypt.
    existing.repopulate_secrets_from_state();
    existing.rebuild_private_actions_state();
    key_changed
}

/// Whether the room set is COMPLETELY loaded — safe to decide new-vs-overwrite.
///
/// Under the in-place redesign this decision is safety-critical: deciding
/// "no room" on an incomplete view would route a real, populated room to the
/// build-empty NEW path and overwrite its populated persisted slot (data loss).
///
/// Requires ALL of (Codex round-6 P1-1, round-9 P1):
/// - the startup delegate load RESOLVED (`Loaded`) — `Loading`/`Migrating` mean
///   "we don't know the set yet"; `LoadFailed` means a known room failed;
/// - NO listed room's fetch failed (`!saw_fetch_failure`). `per_room_terminal`
///   resolves to `Loaded` the instant ≥1 room materialized even if OTHER listed
///   rooms failed to hydrate, so `Loaded` alone is not "complete". A room absent
///   from `ROOMS` because its fetch failed would be misclassified as new; and
/// - the freenet/river#345 RECOVERY is not in progress (`!recovery_in_progress`).
///   The interrupted-legacy-migration recovery sets `Loaded` (to render the
///   partial list) BEFORE background workers restore rooms still missing from the
///   partial per-room index. Importing for one of those in that window would
///   overwrite its recovered slot with empty state. So we wait for recovery too.
///
/// If any condition fails the caller refuses the import ("some rooms didn't
/// finish loading — retry") rather than risk classifying a real room as new.
fn rooms_load_is_authoritative(
    state: crate::components::app::chat_delegate::RoomsLoadState,
    saw_fetch_failure: bool,
    recovery_in_progress: bool,
) -> bool {
    matches!(
        state,
        crate::components::app::chat_delegate::RoomsLoadState::Loaded
    ) && !saw_fetch_failure
        && !recovery_in_progress
}

/// How long the identity-import dialog says "Loading your rooms" on one load
/// attempt, with no load work left in flight, before it also offers "Retry
/// loading rooms" (freenet/river#1219). Some stuck loads record no failure and
/// leave the journal gate `Pending` (a room list that is never answered, a
/// recovery pass that ends without merging a room), so without this the dialog
/// waits for the rest of the session with no way out. A normal load, even the
/// first after an upgrade, enables Import in about 0-12 s; one on a busy node
/// has been measured at 26 s (#809), and the offer also waits for the load's
/// own work to finish (see [`import_wait`]).
const IMPORT_LOAD_STALL_MS: u64 = 30_000;

/// How long the dialog waits for Import (from opening, or from the room set
/// ceasing to be authoritative while open) before it offers "Retry loading
/// rooms" whatever the load is doing (freenet/river#1219). [`IMPORT_LOAD_STALL_MS`] is the
/// early offer and needs a quiet load; this ceiling covers the loads that are
/// never quiet: a load-worker count that leaks (the load's 60 s backstop exists
/// because one can), a journal walk that does not end, or a connection that
/// reconnects, and so begins a new load attempt, more often than every 30 s.
/// New attempts and in-flight work do not reset it.
const IMPORT_LOAD_CEILING_MS: u64 = 180_000;

#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
thread_local! {
    /// Test-only overrides of [`IMPORT_LOAD_STALL_MS`] and
    /// [`IMPORT_LOAD_CEILING_MS`], set by the `setImportLoadStallMs` and
    /// `setImportLoadCeilingMs` hooks in `test_hooks.rs`, so a spec need not
    /// wait minutes. Read on every tick, so a spec can hold the clock with a
    /// large value and release it with a small one.
    static IMPORT_LOAD_STALL_OVERRIDE_MS: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
    static IMPORT_LOAD_CEILING_OVERRIDE_MS: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub(crate) fn set_import_load_stall_ms_override(ms: u64) {
    IMPORT_LOAD_STALL_OVERRIDE_MS.with(|wait| wait.set(Some(ms)));
}

#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub(crate) fn set_import_load_ceiling_ms_override(ms: u64) {
    IMPORT_LOAD_CEILING_OVERRIDE_MS.with(|wait| wait.set(Some(ms)));
}

fn import_load_stall_ms() -> u64 {
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    if let Some(ms) = IMPORT_LOAD_STALL_OVERRIDE_MS.with(|wait| wait.get()) {
        return ms;
    }
    IMPORT_LOAD_STALL_MS
}

fn import_load_ceiling_ms() -> u64 {
    #[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
    if let Some(ms) = IMPORT_LOAD_CEILING_OVERRIDE_MS.with(|wait| wait.get()) {
        return ms;
    }
    IMPORT_LOAD_CEILING_MS
}

/// What the identity-import dialog shows in place of an enabled Import button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImportWait {
    /// The room set is authoritative: Import is enabled.
    Ready,
    /// A listed room failed to load: "Retry loading rooms".
    LoadFailed,
    /// The migration journal blocks the import: "Import anyway".
    MigrationIncomplete,
    /// An earlier River version has not answered: "Import anyway".
    MigrationUnresolved,
    /// Still loading: a message, no action.
    Loading,
    /// Still loading, and either [`IMPORT_LOAD_STALL_MS`] passed on this load
    /// attempt with no load work in flight, or [`IMPORT_LOAD_CEILING_MS`]
    /// passed in the current wait for Import: "Retry loading rooms", so the dialog
    /// always has a way out (freenet/river#1219).
    LoadingStalled,
}

/// Pick what the identity-import dialog shows.
///
/// `stalled`: the dialog has waited at least [`IMPORT_LOAD_STALL_MS`] on the
/// current load attempt. `load_idle`: no load worker and no migration-journal
/// `begin` or walk is in flight. `past_ceiling`: at least
/// [`IMPORT_LOAD_CEILING_MS`] in the current wait for Import ([`ImportStallClock`]).
///
/// A load that is still working is not offered Retry early: Retry begins a new
/// attempt, which stops counting the old attempt's workers and re-fires the
/// legacy sweep into the node queue that may be what makes the load slow.
/// Every delegate round trip under those workers, `begin` and the walk times
/// out after 10 s (`chat_delegate::await_delegate_response_outcome`), so a
/// working load normally goes idle. The ceiling is for the loads that do not:
/// past it Retry is offered whatever is in flight.
fn import_wait(
    rooms_hydrated: bool,
    saw_fetch_failure: bool,
    journal_gate: crate::components::app::freenet_api::migration_journal::ImportGate,
    stalled: bool,
    load_idle: bool,
    past_ceiling: bool,
) -> ImportWait {
    use crate::components::app::freenet_api::migration_journal::ImportGate;
    if rooms_hydrated {
        ImportWait::Ready
    } else if saw_fetch_failure {
        ImportWait::LoadFailed
    } else if journal_gate == ImportGate::Blocked {
        ImportWait::MigrationIncomplete
    } else if journal_gate == ImportGate::Unresolved {
        ImportWait::MigrationUnresolved
    } else if past_ceiling || (stalled && load_idle) {
        ImportWait::LoadingStalled
    } else {
        ImportWait::Loading
    }
}

/// What the stall clock reports: the inputs `stalled` and `past_ceiling` of
/// [`import_wait`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ImportStall {
    /// [`IMPORT_LOAD_STALL_MS`] has passed on the current load attempt.
    stalled: bool,
    /// [`IMPORT_LOAD_CEILING_MS`] has passed in the current wait for Import.
    past_ceiling: bool,
}

/// Whether the import dialog's last render found the room set authoritative
/// (Import enabled). Written by the render, read by the stall clock's task,
/// which reads no signal.
static IMPORT_DIALOG_READY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set by the dialog's Retry; the stall clock takes it on its next tick.
static IMPORT_RETRY_PRESSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The import dialog's waits, in wall-clock time (a throttled background tab
/// wakes rarely, and must still see the real time waited when it does). Each
/// wait starts at the first tick that sees it, so time before a wait began (a
/// sleep while the dialog was at Ready) is not counted; time slept within a
/// wait is, as intended. If the clock goes backwards, a recorded start later
/// than now is moved back to now, so the offers are not hidden until real
/// time catches up.
/// The stall wait counts from the start of the current load attempt, so a
/// fresh load (a reconnect, or Retry) is never shown as stalled because an
/// earlier one was. The ceiling counts from the start of the current wait for
/// Import (the dialog opening, or the room set ceasing to be authoritative);
/// new load attempts do not reset it. After a Retry the ceiling offers Retry
/// again only once the stall wait has passed, so Retry cannot be pressed
/// again at once.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ImportStallClock {
    attempt: u32,
    attempt_since_ms: f64,
    /// `None` while the room set is authoritative.
    waiting_since_ms: Option<f64>,
    retried_at_ms: Option<f64>,
}

impl ImportStallClock {
    fn start(attempt: u32, now_ms: f64) -> Self {
        Self {
            attempt,
            attempt_since_ms: now_ms,
            waiting_since_ms: Some(now_ms),
            retried_at_ms: None,
        }
    }

    /// The waits at `now_ms` with `attempt` current. `ready`: the room set is
    /// authoritative. `retried`: Retry was pressed since the last tick.
    fn observe(
        &mut self,
        attempt: u32,
        now_ms: f64,
        ready: bool,
        retried: bool,
        stall_ms: u64,
        ceiling_ms: u64,
    ) -> ImportStall {
        if retried {
            self.retried_at_ms = Some(now_ms);
        }
        // The clock went backwards: no start is later than now.
        for at in [
            Some(&mut self.attempt_since_ms),
            self.waiting_since_ms.as_mut(),
            self.retried_at_ms.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            *at = at.min(now_ms);
        }
        if ready {
            self.attempt = attempt;
            self.waiting_since_ms = None;
            return ImportStall::default();
        }
        // A new attempt, or the first tick of a new wait for Import.
        if attempt != self.attempt || self.waiting_since_ms.is_none() {
            self.attempt = attempt;
            self.attempt_since_ms = now_ms;
        }
        let waiting_since = *self.waiting_since_ms.get_or_insert(now_ms);
        // `u64 as f64` rounds a huge hold value but never makes it small.
        let waited = |since: f64, wait_ms: u64| now_ms - since >= wait_ms as f64;
        ImportStall {
            stalled: waited(self.attempt_since_ms, stall_ms),
            past_ceiling: waited(waiting_since, ceiling_ms)
                && self.retried_at_ms.is_none_or(|at| waited(at, stall_ms)),
        }
    }
}

/// How often the clock looks at the time for a `wait_ms` wait: a sixth of it,
/// between 50 ms and one second.
fn import_stall_tick_ms(wait_ms: u64) -> u64 {
    (wait_ms / 6).clamp(50, 1_000)
}

/// Start (`running`) or stop the import dialog's stall clock. Bumping
/// `generation`, the dialog's own counter, stops the clock of an earlier open
/// (and the dialog bumps it when it unmounts). The task reads no signal and
/// writes `stall` only inside `defer`, and only when the value changes.
fn restart_import_stall_clock(
    generation: std::rc::Rc<std::cell::Cell<u64>>,
    stall: Signal<ImportStall>,
    running: bool,
) {
    let mine = generation.get().wrapping_add(1);
    generation.set(mine);
    let set_stall = move |value: ImportStall| {
        crate::util::defer(move || {
            if stall.try_peek().is_ok_and(|s| *s != value) {
                crate::util::try_set(stall, value);
            }
        });
    };
    set_stall(ImportStall::default());
    if !running {
        return;
    }
    let now = crate::components::app::sync_info::now_ms;
    IMPORT_RETRY_PRESSED.store(false, std::sync::atomic::Ordering::Relaxed);
    crate::util::safe_spawn_local(async move {
        let mut clock = ImportStallClock::start(
            crate::components::app::chat_delegate::current_load_attempt(),
            now(),
        );
        loop {
            let stall_ms = import_load_stall_ms();
            let ceiling_ms = import_load_ceiling_ms();
            let tick_ms = import_stall_tick_ms(stall_ms.min(ceiling_ms));
            crate::util::sleep(crate::util::millis(tick_ms)).await;
            if generation.get() != mine {
                return;
            }
            let attempt = crate::components::app::chat_delegate::current_load_attempt();
            let ready = IMPORT_DIALOG_READY.load(std::sync::atomic::Ordering::Relaxed);
            let retried = IMPORT_RETRY_PRESSED.swap(false, std::sync::atomic::Ordering::Relaxed);
            set_stall(clock.observe(attempt, now(), ready, retried, stall_ms, ceiling_ms));
        }
    });
}

/// Complete an identity import (freenet/river#414 redesign).
///
/// Splits the two genuinely-different cases:
/// - **New room** (not in `ROOMS`): build an empty placeholder + let the
///   GET-first sync fill it — the correct path for a room this client has
///   never seen.
/// - **Overwrite** (already in `ROOMS`): swap the identity IN PLACE and KEEP
///   the existing `room_state`. Room state is identity-independent, so an
///   overwrite must not throw it away and re-fetch (the old empty-rebuild was
///   the root of the sync-reset / stale-load / bogus-delta cluster).
///
/// Reaching this function means the import is committing: every validation error
/// (invalid token, still-loading room set) returns in the CALLER before this is
/// called. So this is the success path: it shows a brief "Identity imported!"
/// flash and then auto-dismisses the dialog via `close` (the caller's
/// `reset_and_close`). The error branches stay in the caller and keep the dialog
/// open showing the error.
///
/// Precondition: the caller has confirmed the room set is authoritative
/// (`rooms_load_is_authoritative`), so the new-vs-overwrite decision below is
/// reliable and can't misclassify a real room as new during startup.
fn complete_identity_import(
    export: IdentityExport,
    mut success_msg: Signal<Option<String>>,
    mut error_msg: Signal<Option<String>>,
    close: impl Fn() + Copy + 'static,
) {
    let owner_key = export.room_owner;
    let new_sk = export.signing_key.clone();
    commit_identity(
        owner_key,
        new_sk,
        false,
        move |rooms| {
            Some(match rooms.map.get_mut(&owner_key) {
                // OVERWRITE: swap the identity in place, KEEP room_state.
                Some(existing) => {
                    let changed = swap_room_identity_in_place(existing, export);
                    // Build the heal against the KEPT state (secrets were just
                    // repopulated for the new identity by the swap). Returns None
                    // when self isn't stranded, isn't a member, or, for a private
                    // room, the secret isn't available yet (deferred, no leak).
                    (
                        changed,
                        existing.build_member_info_heal(&existing.room_state),
                    )
                }
                // NEW room: empty placeholder; the GET-first sync fills it.
                None => {
                    rooms
                        .map
                        .insert(owner_key, build_imported_room_data(export));
                    (false, None)
                }
            })
        },
        move |_| {
            // Success flash. The in-place swap KEEPS `room_state`, so there is no
            // re-fetch to wait on: just confirm the import landed.
            success_msg.set(Some("Identity imported!".to_string()));
            error_msg.set(None);
        },
    );

    // Auto-dismiss the dialog after the brief success flash (Ian hit the modal
    // staying open after a successful import). Only the SUCCESS path reaches here,
    // so error branches (which return in the caller) keep the dialog open.
    //
    // Signal-safety (.claude/rules/dioxus-signal-safety.md): the delay uses the
    // WASM-safe `sleep`, and the close runs inside `defer()` (never a raw
    // setTimeout on signal mutations). The close is GUARDED on the success flash
    // still being shown, so if the user manually closed and reopened the modal
    // within the window we don't clobber their fresh state (`reset_and_close`
    // clears `success_msg`, so a reopened modal reads `None` here).
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(crate::util::millis(1200)).await;
        crate::util::defer(move || {
            if success_msg.try_read().is_ok_and(|m| m.is_some()) {
                close();
            }
        });
    });
}

/// What an `apply` step of [`commit_identity`] did: whether the signing key
/// changed, and the new identity's member-info heal to send. `None`: it refused,
/// and changed nothing.
type AppliedIdentity = Option<(
    bool,
    Option<river_core::room_state::member_info::AuthorizedMemberInfo>,
)>;

/// Make `new_sk` the user's identity in room `owner_key`: `apply` changes the
/// room set, and everything an identity change needs around it happens here (the
/// source rank, the leave tombstone, the heal, the DM prune, the save and the
/// delegate's signing key). `done` runs in the same deferred step, with whether
/// `apply` took effect. `may_refuse`: `apply` checks the room first.
fn commit_identity(
    owner_key: VerifyingKey,
    new_sk: SigningKey,
    may_refuse: bool,
    apply: impl FnOnce(&mut crate::room_data::Rooms) -> AppliedIdentity + 'static,
    done: impl FnOnce(bool) + 'static,
) {
    // Migrate the imported signing key to the delegate immediately. Without
    // this, the delegate may have a stale key from a prior session, causing
    // all message signatures to be rejected by the contract ("State
    // verification failed: Invalid signature").
    let room_key_bytes = owner_key.to_bytes();

    // Rank this identity above every delegate generation IMMEDIATELY —
    // synchronously, before the deferred swap below and before the spawned
    // `migrate_signing_key` (which marks it too). Merge resolves identity
    // conflicts by source rank (freenet/river#527), and a legacy response can
    // land in the window between this call and the swap; marking here means
    // such a response loses the conflict instead of undoing the import.
    //
    // Not when `apply` may still refuse: that would freeze whatever identity a
    // running migration has reached. Ranked with the swap instead, below.
    if !may_refuse {
        crate::components::app::chat_delegate::mark_identity_source_authoritative(room_key_bytes);
    }

    // Defer signal mutations to a clean execution context to prevent RefCell
    // re-entrant borrow panics.
    //
    // KNOWN LIMITATION — multi-tab reversal (freenet/river#420). This overwrite
    // updates THIS session's identity and re-saves the per-room delegate slot,
    // but a SECOND tab/device for the same room still holding the OLD identity
    // will write it back as `RoomSlot::Present` on its next save.
    // `chat_delegate::reconcile_room_present` is local-authoritative on a
    // self_sk conflict (last-writer-wins; there is no identity generation to
    // decide which is newer), so on the next cold load a stale tab can silently
    // undo the replacement. Full multi-tab identity coordination is out of scope
    // for this get-unstuck escape hatch; the proper fix is a persisted
    // identity-generation counter (see #420). The confirm dialog tells the user
    // to close other tabs/devices first, which avoids the reversal in practice.
    crate::util::defer(move || {
        // Drives the DM-state prune below: true only when an overwrite actually
        // swaps to a different signing key.
        let mut identity_changed = false;
        // For an OVERWRITE only: the new identity's member_info heal, built inside
        // the borrow and sent AFTER it releases (the same ordering the UPDATE-path
        // heal uses). An in-place overwrite does NO GET, so without this the new
        // identity would render "Unknown" to peers until an unrelated future heal
        // (freenet/river#414, Codex round-6 P2-4). A NEW room GET-first-syncs, so
        // its GET-path heal covers it.
        let mut pending_member_info_heal = None;
        let mut applied = false;
        ROOMS.with_mut(|rooms| {
            let Some((changed, heal)) = apply(rooms) else {
                return;
            };
            applied = true;
            crate::components::app::chat_delegate::mark_identity_source_authoritative(
                room_key_bytes,
            );
            identity_changed = changed;
            pending_member_info_heal = heal;
            // Importing is an explicit rejoin: clear any leave tombstone and
            // record the rejoin so a remote `Tombstone` slot is overwritten with
            // `Present` rather than adopting the leave (freenet/river#247/#345).
            // Applies to both the new-room and overwrite paths.
            rooms.removed_rooms.remove(&owner_key);
            crate::components::app::chat_delegate::mark_room_rejoined(owner_key);
        });
        if !applied {
            done(false);
            return;
        }

        // Send the new identity's member_info heal AFTER the ROOMS borrow is
        // released (freenet/river#414 P2-4). `send_member_info_heal_update`
        // builds the member_info-only UPDATE delta and spawns the send itself; it
        // is self-signed and idempotent, so a race with any other heal is safe.
        if let Some(heal_info) = pending_member_info_heal {
            crate::components::app::freenet_api::room_synchronizer::send_member_info_heal_update(
                owner_key, heal_info,
            );
        }

        // Overwriting a DIFFERENT identity: prune the OLD identity's cached
        // outbound-DM plaintext + archive state so it doesn't leak into (or
        // wrongly hide threads for) the new identity — symmetric to the CLI
        // `identity import --force` prune (freenet/river#414). Only on a real
        // key change; a brand-new import or a same-key re-import prunes nothing.
        // The tombstone is keyed to the NEW identity's MemberId so a late DM
        // response drops entries authored by any replaced identity, regardless of
        // their timestamp (freenet/river#414 round-9 P2).
        if identity_changed {
            let new_member_id = MemberId::from(&new_sk.verifying_key());
            crate::components::app::chat_delegate::prune_dm_state_for_room(
                owner_key,
                new_member_id,
            );
        }

        crate::public_room::close();
        CURRENT_ROOM.with_mut(|current| {
            current.owner_key = Some(owner_key);
        });

        // Persist the room (the overwrite's new `self_sk` rides in the per-room
        // delegate slot via `save_rooms_to_delegate`, which the NEEDS_SYNC effect
        // fires) and drive a normal sync. For a NEW room the placeholder is
        // `is_awaiting_initial_sync()`, so the synchronizer takes the GET-first
        // path; for an OVERWRITE the kept `room_state` matches `last_synced_state`,
        // so no bogus delta is sent and no re-fetch is forced. The redesign keeps
        // state, so there is NO forced sync-entry reset here (the old empty-rebuild
        // scaffolding is gone — freenet/river#414).
        crate::components::app::mark_needs_sync(owner_key);

        // Migrate signing key to delegate in background
        crate::util::safe_spawn_local(async move {
            // AUTHORITATIVE: the user just imported/chose this identity, so it
            // becomes the room's current identity and supersedes any stale
            // hydration migration for an old key (freenet/river#414 P1).
            let result = crate::signing::migrate_signing_key(room_key_bytes, &new_sk, true).await;
            match result {
                crate::signing::MigrationResult::Stored
                | crate::signing::MigrationResult::StaleKeyOverwritten
                | crate::signing::MigrationResult::AlreadyCurrent => {
                    dioxus::logger::tracing::info!("Import: signing key migrated to delegate");
                    crate::util::defer(move || {
                        let mut sanitized = false;
                        ROOMS.with_mut(|rooms| {
                            if let Some(rd) = rooms.map.get_mut(&owner_key) {
                                // Guard a rapid second replacement: only mark
                                // migrated if the room's CURRENT identity is
                                // still the one we just migrated. If a newer
                                // import replaced it while this migration ran,
                                // its own migration owns `key_migrated_to_delegate`
                                // — don't mark it for a superseded key
                                // (freenet/river#414).
                                // Compared by IDENTITY, not by the stored
                                // `Option<SigningKey>`: a room that no longer
                                // holds the private half is not the identity
                                // we migrated, so the conservative answer
                                // (bail, leave `key_migrated_to_delegate`
                                // alone) is the same one this guard already
                                // gives for a superseded key.
                                if rd.self_verifying_key() != Some(new_sk.verifying_key()) {
                                    return;
                                }
                                rd.key_migrated_to_delegate = true;
                                // Remove any messages with invalid signatures
                                // left by a stale delegate key
                                let params = ChatRoomParametersV1 { owner: owner_key };
                                let removed = crate::signing::remove_unverifiable_messages(
                                    &mut rd.room_state,
                                    &params,
                                );
                                sanitized = removed > 0;
                            }
                        });
                        if sanitized {
                            crate::components::app::mark_needs_sync(owner_key);
                        }
                    });
                }
                crate::signing::MigrationResult::Failed => {
                    dioxus::logger::tracing::warn!(
                        "Import: delegate key migration failed, will use fallback signing"
                    );
                }
            }
        });

        done(true);
    });
}

/// The user's identity in `room`, without the room's own state: the private key
/// and everything only this device knows about it. The membership record and the
/// member info are looked up first where only the state holds them.
pub(crate) fn identity_copy(room: &crate::room_data::RoomData) -> crate::room_data::RoomData {
    let mut copy = crate::components::app::freenet_api::legacy_cleanup::compact_room(room);
    if copy.self_authorized_member.is_none() {
        let record = room
            .signing_key()
            .and_then(|sk| membership_record(room, sk));
        if let Some((member, chain)) = record {
            copy.self_authorized_member = Some(member);
            copy.invite_chain = chain;
        }
    }
    if copy.self_member_info.is_none() {
        copy.self_member_info = room
            .self_member_id()
            .and_then(|id| room.room_state.member_info.canonical(id))
            .cloned();
    }
    copy
}

/// Make the identity in `old` (an [`identity_copy`]) the one used in `existing`,
/// keeping the room's state. Unlike [`swap_room_identity_in_place`] it needs no
/// membership record: a newcomer never had one. Returns whether it did.
fn adopt_identity_copy(
    existing: &mut crate::room_data::RoomData,
    old: crate::room_data::RoomData,
) -> bool {
    let Some(self_sk) = old.self_sk else {
        return false;
    };
    existing.self_vk = Some(self_sk.verifying_key());
    existing.self_sk = Some(self_sk);
    existing.self_authorized_member = old.self_authorized_member;
    existing.invite_chain = old.invite_chain;
    existing.self_member_info = old.self_member_info;
    existing.self_nickname = old.self_nickname;
    existing.own_purges = old.own_purges;
    // As in `swap_room_identity_in_place`: nothing the replaced identity could
    // decrypt is carried over.
    existing.secrets.clear();
    existing.current_secret_version = None;
    existing.last_secret_rotation = None;
    existing.invitation_secrets = old.invitation_secrets;
    existing.key_migrated_to_delegate = false;
    existing.repopulate_secrets_from_state();
    existing.rebuild_private_actions_state();
    true
}

/// Switch room `owner` from identity `replaced` to the older one in `old`
/// (`archived_recovery::switch_identity`, which has stored `replaced` first).
/// Refused if the room's identity is no longer `replaced`: then what was stored
/// is not what this would overwrite.
pub(crate) async fn adopt_older_identity(
    owner: VerifyingKey,
    replaced: VerifyingKey,
    old: crate::room_data::RoomData,
) -> Result<(), String> {
    let new_sk = old
        .signing_key()
        .cloned()
        .ok_or("The older identity has no private key.")?;
    let (tx, rx) = futures::channel::oneshot::channel();
    commit_identity(
        owner,
        new_sk,
        true,
        move |rooms| {
            let existing = rooms.map.get_mut(&owner)?;
            if existing.self_verifying_key() != Some(replaced)
                || !adopt_identity_copy(existing, old)
            {
                return None;
            }
            let heal = existing.build_member_info_heal(&existing.room_state);
            Some((true, heal))
        },
        move |applied| {
            let _ = tx.send(applied);
        },
    );
    match rx.await {
        Ok(true) => Ok(()),
        _ => Err("Your identity in that room changed meanwhile, so nothing was switched.".into()),
    }
}

#[component]
pub fn ImportIdentityModal(is_active: Signal<bool>) -> Element {
    let mut token_input = use_signal(String::new);
    let error_msg = use_signal(|| None::<String>);
    let success_msg = use_signal(|| None::<String>);
    // The parsed import awaiting overwrite confirmation. `Some` means a room
    // identity already exists for this token's owner, so we prompt to confirm
    // replacing it rather than importing silently (freenet/river#414). This
    // is a SNAPSHOT of the token that was checked: Replace consumes it, NOT a
    // fresh read of the (still-editable) textarea, so editing the token after
    // the warning appears cannot redirect the overwrite to a different room.
    let pending_import = use_signal(|| None::<IdentityExport>);
    let on_close_import = use_callback(move |_| {
        crate::util::defer(move || {
            crate::util::try_set(is_active, false);
            crate::util::try_set(token_input, String::new());
            crate::util::try_set(error_msg, None);
            crate::util::try_set(success_msg, None);
            crate::util::try_set(pending_import, None);
        });
    });

    // The stall clock (freenet/river#1219): `load_stalled` reports whether the
    // dialog has waited `IMPORT_LOAD_STALL_MS` on the current load attempt and
    // whether `IMPORT_LOAD_CEILING_MS` has passed in the current wait for
    // Import, and the
    // "Loading" message then offers Retry (see `import_wait`). Started when the dialog opens
    // and stopped when it closes, and ONLY then: the anchor below subscribes
    // this effect to the app-wide nudge tick, so it re-runs whenever a
    // contended read anywhere nudges, and restarting on every run would keep
    // resetting the wait and hide Retry for good. `last_open` (not a signal)
    // tells a real open or close from such a re-run.
    let stall_generation = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(0u64)));
    let last_open = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(None::<bool>)));
    let load_stalled = use_signal(ImportStall::default);
    {
        // Unmounted while open: stop the clock's task.
        let generation = stall_generation.clone();
        use_drop(move || generation.set(generation.get().wrapping_add(1)));
    }
    use_effect(move || {
        crate::util::signal_guard::anchor();
        let open = match is_active.try_read() {
            Ok(open) => *open,
            Err(_) => {
                crate::util::signal_guard::schedule_nudge();
                return;
            }
        };
        if last_open.replace(Some(open)) == Some(open) {
            return;
        }
        restart_import_stall_clock(stall_generation.clone(), load_stalled, open);
    });

    if !*is_active.read() {
        return rsx! {};
    }

    // Reactive hydration gate (freenet/river#414 redesign, Codex round-6 P1-1 +
    // round-9 P1): the room set must be COMPLETELY loaded AND not mid-recovery
    // before the Import button is enabled, so the new-vs-overwrite decision is
    // never made on an incomplete view (which would build-empty over a real
    // room). Reading `ROOMS_LOAD_STATE` here subscribes the modal so it re-renders
    // when the load resolves; a `ROOMS.try_read()` touch adds a subscription so it
    // ALSO re-renders when #345 recovery hydrates a room (recovery leaves
    // `ROOMS_LOAD_STATE == Loaded` throughout). `saw_fetch_failure()` and
    // `rooms_recovery_in_progress()` are read alongside (non-signal sources).
    // Anchor FIRST, before any fallible read (dioxus-signal-safety.md,
    // freenet/river#555): a contended `try_read` that returns `Err` registers
    // no subscription, so without the anchor and a nudge this modal could stop
    // re-rendering for good and keep Import disabled (#768 review A7).
    crate::util::signal_guard::anchor();
    if ROOMS.try_read().is_err() {
        // subscribe: re-render when recovery hydrates rooms
        crate::util::signal_guard::schedule_nudge();
    }
    // ...and when the migration journal's answer changes (freenet/river#763):
    // its gate is not a signal, so this version counter is.
    if crate::components::app::freenet_api::migration_journal::JOURNAL_GATE_VERSION
        .try_read()
        .is_err()
    {
        crate::util::signal_guard::schedule_nudge();
    }
    // ...and when a load worker finishes (freenet/river#1219, #802):
    // `PENDING_LOADS` is an atomic, so the gate below reads it without a
    // subscription. Without this, a worker finishing last left the dialog on
    // "Loading" until something else re-rendered it.
    if crate::components::app::chat_delegate::LOAD_WORKERS_CHANGED
        .try_read()
        .is_err()
    {
        crate::util::signal_guard::schedule_nudge();
    }
    let journal_gate =
        crate::components::app::freenet_api::migration_journal::current_import_gate();
    let saw_fetch_failure = crate::components::app::chat_delegate::saw_fetch_failure();
    let rooms_hydrated = match crate::components::app::chat_delegate::ROOMS_LOAD_STATE.try_read() {
        Ok(g) => rooms_load_is_authoritative(
            *g,
            saw_fetch_failure,
            crate::components::app::chat_delegate::rooms_recovery_in_progress(),
        ),
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            false
        }
    };
    let stall = match load_stalled.try_read() {
        Ok(stall) => *stall,
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            ImportStall::default()
        }
    };
    let load_idle = crate::components::app::chat_delegate::pending_load_workers() == 0
        && !crate::components::app::freenet_api::migration_journal::current_journal_work_in_flight(
        );
    let wait = import_wait(
        rooms_hydrated,
        saw_fetch_failure,
        journal_gate,
        stall.stalled,
        load_idle,
        stall.past_ceiling,
    );
    IMPORT_DIALOG_READY.store(rooms_hydrated, std::sync::atomic::Ordering::Relaxed);
    // Retry, from either branch that offers it: a fresh load attempt, which
    // lists the rooms again (so the journal `begin` runs if it has not) and
    // starts the stall clock's per-attempt count again. The stalled Retry
    // hides now and returns only after the stall wait (the clock takes
    // `IMPORT_RETRY_PRESSED`), so it cannot be pressed again at once.
    let retry_load = move |_| {
        IMPORT_RETRY_PRESSED.store(true, std::sync::atomic::Ordering::Relaxed);
        crate::components::app::chat_delegate::retry_rooms_load();
        crate::util::defer(move || {
            crate::util::try_set(load_stalled, ImportStall::default());
        });
    };

    // Reset-and-close, matching the deferred pattern in `join_with_code_modal`
    // and `.claude/rules/dioxus-signal-safety.md`: signal mutations from event
    // handlers run inside `crate::util::defer()` so they execute in a clean
    // Dioxus context (no re-entrant `RefCell` borrow, root scope present).
    let reset_and_close = move || {
        crate::util::defer(move || {
            crate::util::try_set(is_active, false);
            crate::util::try_set(error_msg, None);
            crate::util::try_set(success_msg, None);
            crate::util::try_set(pending_import, None);
            crate::util::try_set(token_input, String::new());
        });
    };

    let handle_import =
        move |_| {
            let input = token_input.read().clone();
            match parse_pasted_token(&input) {
                Ok(export) => {
                    let owner_key = export.room_owner;

                    // Safety-critical (freenet/river#414 redesign, Codex round-6
                    // P1-1 + round-9 P1): NEVER decide new-vs-overwrite on an
                    // incompletely-loaded OR mid-recovery room set — a false "no room"
                    // would route a real, populated room to the build-empty NEW path
                    // and overwrite its populated persisted slot. This requires a
                    // COMPLETE load (resolved AND no listed room's fetch failed) AND
                    // that the #345 recovery has finished; a partial load / pending
                    // recovery could be missing the very room being imported. The
                    // Import button is disabled until then (see `rooms_hydrated`); this
                    // is the defense-in-depth net against a click landing before the
                    // render has re-disabled the button.
                    let load_state = crate::components::app::chat_delegate::ROOMS_LOAD_STATE
                        .try_read()
                        .map(|g| *g)
                        .unwrap_or(crate::components::app::chat_delegate::RoomsLoadState::Loading);
                    let saw_failure = crate::components::app::chat_delegate::saw_fetch_failure();
                    let recovery =
                        crate::components::app::chat_delegate::rooms_recovery_in_progress();
                    if !rooms_load_is_authoritative(load_state, saw_failure, recovery) {
                        crate::util::defer(move || {
                            crate::util::try_set(error_msg, Some(
                            "Still finishing loading your rooms — please wait a moment and \
                             try again."
                                .to_string(),
                        ));
                            crate::util::try_set(success_msg, None);
                        });
                        return;
                    }

                    // If we already have an identity for this room, importing would
                    // replace it (and lose the current signing key unless it was
                    // exported). Snapshot the CHECKED token and prompt for
                    // confirmation instead of refusing (freenet/river#414).
                    let already_exists = {
                        let Ok(rooms) = ROOMS.try_read() else {
                            return;
                        };
                        import_room_identity_exists(&rooms, &owner_key)
                    };
                    if already_exists {
                        crate::util::defer(move || {
                            crate::util::try_set(pending_import, Some(export));
                            crate::util::try_set(error_msg, None);
                            crate::util::try_set(success_msg, None);
                        });
                        return;
                    }

                    complete_identity_import(export, success_msg, error_msg, reset_and_close);
                }
                Err(e) => {
                    crate::util::defer(move || {
                        crate::util::try_set(error_msg, Some(e));
                        crate::util::try_set(success_msg, None);
                    });
                }
            }
        };

    // User confirmed replacing the existing identity: import the SNAPSHOT
    // captured when the warning was shown — never a fresh read of the editable
    // textarea (freenet/river#414).
    let handle_replace_confirm = move |_| {
        let live_token = token_input.read().clone();
        let snapshot = pending_import.read().clone();
        let Some(export) = resolve_confirmed_import(snapshot, &live_token) else {
            return;
        };
        // Belt-and-suspenders: bail on a torn ROOMS read rather than acting on
        // inconsistent state. Existence does not change the action — we import
        // the SNAPSHOT either way (complete_identity_import inserts whether or
        // not the room still exists), so the read only guards consistency.
        if ROOMS.try_read().is_err() {
            return;
        }
        crate::util::defer(move || {
            crate::util::try_set(pending_import, None);
        });
        complete_identity_import(export, success_msg, error_msg, reset_and_close);
    };

    // User backed out of the overwrite: drop the snapshot and return to the
    // input state, keeping the pasted token so they can reconsider.
    let handle_replace_cancel = move |_| {
        crate::util::defer(move || {
            crate::util::try_set(pending_import, None);
        });
    };

    rsx! {
        div {
            // z-[60] over the composer: mounted in the rooms rail, before the
            // conversation in the DOM (see `JoinWithCodeModal`).
            "data-testid": "import-identity-backdrop",
            class: "fixed inset-0 bg-black/50 flex items-center justify-center z-[60]",
            onclick: move |_| reset_and_close(),
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "import-identity-modal".to_string(),
                on_close: Some(on_close_import),
            }
            div {
                id: "import-identity-modal",
                role: "dialog",
                "aria-modal": "true",
                "aria-labelledby": "import-identity-modal-title",
                tabindex: "-1",
                class: "bg-panel border border-border rounded-xl shadow-lg p-6 max-w-lg w-full mx-4",
                onclick: move |e| e.stop_propagation(),
                h3 {
                    id: "import-identity-modal-title",
                    class: "text-[16px] font-semibold text-text mb-4",
                    "Import Identity"
                }
                p { class: "text-[13px] text-text-muted mb-3",
                    "Paste a River identity token exported from another client."
                }
                textarea {
                    "aria-label": "Identity token",
                    class: "w-full h-40 bg-surface border border-border rounded-xl p-3 text-xs font-mono text-text resize-none",
                    placeholder: "-----BEGIN RIVER IDENTITY-----\n...\n-----END RIVER IDENTITY-----",
                    value: "{token_input}",
                    // Controlled input: set the value signal synchronously (the
                    // documented signal-safety exception — a deferred write to a
                    // controlled input's bound value lags the DOM and drops
                    // keystrokes). Editing the token invalidates any pending
                    // overwrite confirmation so the warning can't outlive the
                    // token it was raised for (freenet/river#414). The
                    // `pending_import` clear IS deferred, though: the component
                    // subscribes to it (the confirm-vs-input branch below), so a
                    // synchronous clear could re-render mid-write and hit the
                    // Firefox-mobile `RefCell already borrowed` panic. Only defer
                    // when something is actually pending, so a normal keystroke
                    // doesn't schedule a setTimeout.
                    oninput: move |e| {
                        token_input.set(e.value());
                        if pending_import.try_read().is_ok_and(|p| p.is_some()) {
                            crate::util::defer(move || {
                                crate::util::try_set(pending_import, None);
                            });
                        }
                    },
                }
                if let Some(err) = &*error_msg.read() {
                    div {
                        "data-testid": "import-identity-error",
                        class: "mt-2 text-sm text-danger",
                        "{err}"
                    }
                }
                if let Some(msg) = &*success_msg.read() {
                    div { class: "mt-2 text-sm text-success",
                        "{msg}"
                    }
                }
                if pending_import.read().is_some() {
                    // A room identity already exists — warn before replacing it.
                    div {
                        "data-testid": "import-identity-replace-warning",
                        class: "mt-3 text-sm text-text bg-warning-bg border-l-[3px] border-warning rounded-lg p-3",
                        "This room already has an identity. Importing will REPLACE it \u{2014} you'll lose access to your current identity for this room unless you've exported it first."
                    }
                    // Multi-tab reversal caveat (freenet/river#420): another
                    // session still on the old identity can write it back and undo
                    // the switch on next load, so tell the user to close them first.
                    div {
                        "data-testid": "import-identity-replace-multitab-warning",
                        class: "mt-2 text-sm text-text bg-warning-bg border-l-[3px] border-warning rounded-lg p-3",
                        "Close any other tabs or devices open to this room first. A session still using the old identity can write it back and undo the switch."
                    }
                    div { class: "flex justify-end gap-3 mt-4",
                        button {
                            "data-testid": "import-identity-replace-cancel",
                            class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                            onclick: handle_replace_cancel,
                            "Cancel"
                        }
                        button {
                            "data-testid": "import-identity-replace-confirm",
                            class: "px-4 py-2 bg-danger hover:bg-danger-hover text-white text-sm font-medium rounded-lg transition-colors",
                            onclick: handle_replace_confirm,
                            "Replace identity"
                        }
                    }
                } else {
                    // Until the room set is authoritative, importing could
                    // misclassify a real room as new and overwrite it with empty
                    // state — so the Import button waits for hydration
                    // (freenet/river#414 redesign).
                    if wait != ImportWait::Ready {
                        if wait == ImportWait::LoadFailed {
                            // A partial load FAILED: the rail shows `List` (some
                            // room exists) so its own Retry control is hidden, and
                            // without a way out the import would be blocked
                            // indefinitely. Give the user a working retry that
                            // re-fires the load; the gate clears reactively once
                            // the missing rooms hydrate (freenet/river#414 round-10 P2).
                            div {
                                "data-testid": "import-identity-load-failed",
                                class: "mt-3 text-sm text-warning-text",
                                "Some rooms didn't finish loading, so importing is paused to avoid overwriting one. Retry loading your rooms to continue."
                            }
                            div { class: "flex justify-end mt-2",
                                button {
                                    "data-testid": "import-identity-retry-load",
                                    class: "px-3 py-1.5 bg-surface hover:bg-surface-hover text-text text-xs rounded-lg transition-colors border border-border",
                                    onclick: retry_load,
                                    "Retry loading rooms"
                                }
                            }
                        } else if wait == ImportWait::MigrationIncomplete {
                            // The migration journal cannot confirm every room
                            // moved over from an earlier River version (an
                            // interrupted move, items it could not read, or the
                            // record itself unreadable), and that can last if an
                            // old copy is unreachable on this node. The user may
                            // go ahead knowingly; this ignores the journal's
                            // answer for this session and resolves nothing
                            // (freenet/river#763; a real way to give up on an
                            // entry is freenet-migrate#39).
                            div {
                                "data-testid": "import-identity-migration-incomplete",
                                class: "mt-3 text-sm text-warning-text",
                                "Some rooms from an earlier version of River may not have finished moving over. Importing now could overwrite one of them. River keeps trying on each load; import anyway only if you know the room is not one of them."
                            }
                            div { class: "flex justify-end mt-2",
                                button {
                                    "data-testid": "import-identity-override-migration",
                                    class: "px-3 py-1.5 bg-surface hover:bg-surface-hover text-text text-xs rounded-lg transition-colors border border-border",
                                    onclick: move |_| {
                                        crate::components::app::freenet_api::migration_journal::override_import_gate();
                                    },
                                    "Import anyway"
                                }
                            }
                        } else if wait == ImportWait::MigrationUnresolved {
                            // An earlier River version's data on this node has
                            // not answered yet: an identity imported now would
                            // win over the one it brings later. It may never
                            // answer (a version this node cannot run), so the
                            // user may go ahead knowingly (#768).
                            div {
                                "data-testid": "import-identity-migration-unresolved",
                                class: "mt-3 text-sm text-warning-text",
                                "Rooms from an earlier version of River on this node haven't answered yet. Importing now could replace the identity one of them brings back. River keeps checking on each load; import anyway only if you know the room is not one of them."
                            }
                            div { class: "flex justify-end mt-2",
                                button {
                                    "data-testid": "import-identity-override-unresolved",
                                    class: "px-3 py-1.5 bg-surface hover:bg-surface-hover text-text text-xs rounded-lg transition-colors border border-border",
                                    onclick: move |_| {
                                        crate::components::app::freenet_api::migration_journal::override_import_gate();
                                    },
                                    "Import anyway"
                                }
                            }
                        } else if wait == ImportWait::LoadingStalled {
                            // Still loading well past a normal load, with no
                            // recorded failure and nothing left in flight
                            // (freenet/river#1219): the room list may never
                            // have been answered, or a recovery pass left the
                            // load unresolved. Offer the same retry as a failed
                            // load, so the dialog always has a way out.
                            div {
                                "data-testid": "import-identity-load-stalled",
                                class: "mt-3 text-sm text-warning-text",
                                "Still loading your rooms. If this doesn't finish, you can retry loading them."
                            }
                            div { class: "flex justify-end mt-2",
                                button {
                                    "data-testid": "import-identity-retry-load",
                                    class: "px-3 py-1.5 bg-surface hover:bg-surface-hover text-text text-xs rounded-lg transition-colors border border-border",
                                    onclick: retry_load,
                                    "Retry loading rooms"
                                }
                            }
                        } else {
                            div {
                                "data-testid": "import-identity-loading-rooms",
                                class: "mt-3 text-[13px] text-text-muted",
                                "Loading your rooms. The import will be available in a moment."
                            }
                        }
                    }
                    div { class: "flex justify-end gap-3 mt-4",
                        button {
                            class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                            onclick: move |_| reset_and_close(),
                            "Cancel"
                        }
                        button {
                            "data-testid": "import-identity-submit",
                            class: "px-4 py-2 bg-surface hover:bg-surface-hover border border-border-hover text-text text-[15px] font-medium rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                            disabled: wait != ImportWait::Ready,
                            onclick: handle_import,
                            "Import"
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {

    /// Taking an older identity and then switching back restores both exactly,
    /// and never touches the room's own state.
    #[test]
    fn switching_to_an_older_identity_and_back_loses_neither() {
        let owner = SigningKey::from_bytes(&[61u8; 32]).verifying_key();
        let room = |seed: u8, name: &str| {
            let mut room = crate::room_data::test_minimal_room_data(owner);
            room.self_sk = Some(SigningKey::from_bytes(&[seed; 32]));
            room.self_vk = room.self_sk.as_ref().map(|k| k.verifying_key());
            room.self_nickname = Some(name.to_owned());
            room.key_migrated_to_delegate = true;
            room
        };
        let (mut live, old) = (room(62, "New"), room(63, "Old"));
        let state = live.room_state.clone();
        let replaced = identity_copy(&live);

        assert!(adopt_identity_copy(&mut live, identity_copy(&old)));
        assert_eq!(live.self_verifying_key(), old.self_verifying_key());
        assert_eq!(live.self_nickname.as_deref(), Some("Old"));
        assert!(
            !live.key_migrated_to_delegate,
            "the delegate still signs with the other key"
        );

        assert!(adopt_identity_copy(&mut live, replaced.clone()));
        assert_eq!(live.self_verifying_key(), replaced.self_verifying_key());
        assert_eq!(live.self_nickname.as_deref(), Some("New"));
        assert_eq!(live.room_state, state);

        // A copy without a private key changes nothing.
        let mut keyless = replaced;
        keyless.self_sk = None;
        assert!(!adopt_identity_copy(&mut live, keyless));
        assert_eq!(live.self_nickname.as_deref(), Some("New"));
    }

    /// freenet/river#1219: what the identity-import dialog shows for each
    /// combination of load, journal, stall clock and in-flight load work. The
    /// rule that matters: every state that disables Import either clears by
    /// itself or offers an action. "Loading" offers Retry once the per-attempt
    /// wait has run out AND nothing is left in flight, or once the ceiling has
    /// passed whatever is in flight.
    #[test]
    fn import_wait_per_state() {
        use super::{import_wait, ImportWait};
        use crate::components::app::freenet_api::migration_journal::ImportGate;
        let gates = [
            ImportGate::Open,
            ImportGate::Pending,
            ImportGate::Blocked,
            ImportGate::Unresolved,
        ];
        let flags = [false, true];
        for gate in gates {
            for failure in flags {
                for stalled in flags {
                    for idle in flags {
                        for ceiling in flags {
                            // Authoritative: Import is enabled whatever else
                            // holds (`rooms_hydrated` already requires no
                            // failure and an open gate).
                            assert_eq!(
                                import_wait(true, failure, gate, stalled, idle, ceiling),
                                ImportWait::Ready
                            );
                            // Not authoritative: never Ready.
                            assert_ne!(
                                import_wait(false, failure, gate, stalled, idle, ceiling),
                                ImportWait::Ready
                            );
                            // A recorded failure always offers Retry.
                            if failure {
                                assert_eq!(
                                    import_wait(false, true, gate, stalled, idle, ceiling),
                                    ImportWait::LoadFailed
                                );
                            }
                        }
                    }
                }
            }
        }
        for stalled in flags {
            for idle in flags {
                for ceiling in flags {
                    assert_eq!(
                        import_wait(false, false, ImportGate::Blocked, stalled, idle, ceiling),
                        ImportWait::MigrationIncomplete
                    );
                    assert_eq!(
                        import_wait(false, false, ImportGate::Unresolved, stalled, idle, ceiling),
                        ImportWait::MigrationUnresolved
                    );
                }
            }
        }
        // The #1219 states: the journal never began (Pending), or the load
        // never became authoritative with the gate Open (a recovery pass left
        // `Migrating`, or the backstop wrote `LoadFailed` with no failure).
        for gate in [ImportGate::Pending, ImportGate::Open] {
            assert_eq!(
                import_wait(false, false, gate, false, true, false),
                ImportWait::Loading
            );
            assert_eq!(
                import_wait(false, false, gate, true, true, false),
                ImportWait::LoadingStalled
            );
            // A load still working is not offered Retry early.
            assert_eq!(
                import_wait(false, false, gate, true, false, false),
                ImportWait::Loading
            );
            assert_eq!(
                import_wait(false, false, gate, false, false, false),
                ImportWait::Loading
            );
            // Past the ceiling, Retry whatever is in flight and however recent
            // the current attempt (a leaked worker count, an endless walk, a
            // connection that keeps reconnecting).
            for stalled in flags {
                for idle in flags {
                    assert_eq!(
                        import_wait(false, false, gate, stalled, idle, true),
                        ImportWait::LoadingStalled
                    );
                }
            }
        }
    }

    /// freenet/river#1219: the stall clock, in wall-clock time. The early wait
    /// counts from the start of the current load attempt, so a new attempt (a
    /// reconnect, or Retry) starts it again; the ceiling counts from the start
    /// of the current wait for Import and new attempts do not reset it. A
    /// clock that wakes rarely (a throttled background tab) sees the real time
    /// waited.
    #[test]
    fn import_stall_clock_counts_wall_time() {
        use super::{ImportStall, ImportStallClock};
        let quiet = ImportStall::default();
        let stalled = ImportStall {
            stalled: true,
            past_ceiling: false,
        };
        let both = ImportStall {
            stalled: true,
            past_ceiling: true,
        };
        let mut clock = ImportStallClock::start(7, 1_000.0);
        assert_eq!(clock.observe(7, 1_100.0, false, false, 300, 10_000), quiet);
        assert_eq!(
            clock.observe(7, 1_300.0, false, false, 300, 10_000),
            stalled
        );
        // A new attempt: the early wait starts over.
        assert_eq!(clock.observe(8, 1_400.0, false, false, 300, 10_000), quiet);
        assert_eq!(clock.observe(8, 1_699.0, false, false, 300, 10_000), quiet);
        assert_eq!(
            clock.observe(8, 1_700.0, false, false, 300, 10_000),
            stalled
        );
        // One wake-up after a long sleep sees the whole wait.
        let mut asleep = ImportStallClock::start(1, 0.0);
        assert_eq!(
            asleep.observe(1, 200_000.0, false, false, 30_000, 180_000),
            both
        );
        // A larger wait read later (the test hook's hold) holds; a smaller one
        // applies to the time already waited.
        let mut held = ImportStallClock::start(1, 0.0);
        assert_eq!(
            held.observe(1, 5_000.0, false, false, u64::MAX, u64::MAX),
            quiet
        );
        assert_eq!(
            held.observe(1, 5_000.0, false, false, 1_500, u64::MAX),
            stalled
        );
        // The ceiling: attempts that never stay long enough to stall (a
        // connection reconnecting every 20 s) still reach it.
        let mut flapping = ImportStallClock::start(0, 0.0);
        let mut at = 0.0;
        for attempt in 1..=9u32 {
            at += 20_000.0;
            let seen = flapping.observe(attempt, at, false, false, 30_000, 180_000);
            assert!(!seen.stalled, "attempt {attempt} never waited 30 s");
            assert_eq!(seen.past_ceiling, at >= 180_000.0, "at {at} ms");
        }
        // Retry past the ceiling: not offered again until the stall wait has
        // passed, and the ceiling itself is not reset.
        assert_eq!(
            flapping.observe(10, at + 1.0, false, true, 30_000, 180_000),
            quiet
        );
        assert!(
            !flapping
                .observe(10, at + 29_000.0, false, false, 30_000, 180_000)
                .past_ceiling
        );
        assert!(
            flapping
                .observe(11, at + 30_001.0, false, false, 30_000, 180_000)
                .past_ceiling,
            "a new attempt after the Retry wait is still past the ceiling"
        );
        // Ready for longer than the ceiling, then a new attempt (a reconnect,
        // or a wake from sleep with the clock jumped forward): the wait starts
        // then, so neither offer shows at once.
        let mut was_ready = ImportStallClock::start(1, 0.0);
        assert_eq!(
            was_ready.observe(1, 1_000.0, true, false, 30_000, 180_000),
            quiet
        );
        assert_eq!(
            was_ready.observe(2, 400_000.0, false, false, 30_000, 180_000),
            quiet
        );
        assert_eq!(
            was_ready.observe(2, 400_000.0 + 180_000.0, false, false, 30_000, 180_000),
            both
        );
        // The clock goes back an hour: each wait counts from then, so both
        // offers come within their waits rather than an hour later.
        let mut back = ImportStallClock::start(1, 10_000_000.0);
        assert_eq!(
            back.observe(1, 10_000_000.0, false, true, 30_000, 180_000),
            quiet
        );
        let then = 10_000_000.0 - 3_600_000.0;
        assert_eq!(back.observe(1, then, false, false, 30_000, 180_000), quiet);
        assert_eq!(
            back.observe(1, then + 30_000.0, false, false, 30_000, 180_000),
            stalled
        );
        assert_eq!(
            back.observe(1, then + 180_000.0, false, false, 30_000, 180_000),
            both
        );
        // The same without a new attempt: the early wait also starts then.
        let mut same = ImportStallClock::start(1, 0.0);
        assert_eq!(
            same.observe(1, 1_000.0, true, false, 30_000, 180_000),
            quiet
        );
        assert_eq!(
            same.observe(1, 400_000.0, false, false, 30_000, 180_000),
            quiet
        );
        assert_eq!(super::import_stall_tick_ms(30_000), 1_000);
        assert_eq!(super::import_stall_tick_ms(1_500), 250);
        assert_eq!(super::import_stall_tick_ms(60), 50);
    }

    /// freenet/river#1219: the dialog's wiring, which the native tests cannot
    /// render. Its stalled branch offers the same Retry as a failed load, the
    /// clock starts and stops only on a real open or close (an anchored effect
    /// re-runs on every app-wide nudge, and a restart there would keep
    /// resetting the wait), Retry restarts the load, Retry is held back while
    /// load work is in flight, and the dialog re-renders when a load worker
    /// finishes (#802). The open/close and Retry behaviour also runs in the
    /// browser (`import-identity-loading.spec.ts`).
    #[test]
    fn import_dialog_always_offers_a_way_out() {
        let raw = include_str!("members.rs");
        let src = &raw[..raw.find("mod tests {").expect("a test module")];
        let squeeze = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
        let modal = &src[src
            .find("pub fn ImportIdentityModal(")
            .expect("the import dialog")..];
        let modal = &modal[..modal.find("\n}\n").expect("the dialog ends")];
        let squeezed = squeeze(modal);

        assert!(
            squeezed.contains(&squeeze(
                "LOAD_WORKERS_CHANGED\n.try_read()\n.is_err()\n{\ncrate::util::signal_guard::schedule_nudge();"
            )),
            "the dialog must subscribe to LOAD_WORKERS_CHANGED (with a nudge on contention)"
        );
        assert!(
            squeezed.contains(&squeeze(
                "if last_open.replace(Some(open)) == Some(open) {\n\
                 return;\n\
                 }\n\
                 restart_import_stall_clock(stall_generation.clone(), load_stalled, open);"
            )),
            "the clock must restart only when the dialog opens or closes"
        );
        assert_eq!(
            modal.matches("restart_import_stall_clock(").count(),
            1,
            "only the open/close transition restarts the clock"
        );
        assert!(
            squeezed.contains(&squeeze(
                "let retry_load = move |_| {\n\
                 IMPORT_RETRY_PRESSED.store(true, std::sync::atomic::Ordering::Relaxed);\n\
                 crate::components::app::chat_delegate::retry_rooms_load();"
            )),
            "Retry must restart the load, and tell the clock, which holds the next offer back"
        );
        assert!(
            squeezed.contains(&squeeze(
                "IMPORT_DIALOG_READY.store(rooms_hydrated, std::sync::atomic::Ordering::Relaxed);"
            )),
            "the render must tell the clock when Import is enabled, which ends the wait"
        );
        assert!(
            squeezed.contains(&squeeze(
                "let load_idle = crate::components::app::chat_delegate::pending_load_workers() == 0\n\
                 && !crate::components::app::freenet_api::migration_journal::current_journal_work_in_flight();"
            )),
            "Retry must wait for in-flight load workers and journal work"
        );
        let stalled = modal
            .find("wait == ImportWait::LoadingStalled")
            .expect("a stalled branch");
        let stalled_branch = &modal[stalled..];
        let stalled_branch = &stalled_branch[..stalled_branch
            .find("} else {")
            .expect("the plain loading branch follows")];
        assert!(
            stalled_branch.contains("\"import-identity-retry-load\"")
                && stalled_branch.contains("onclick: retry_load,"),
            "the stalled branch must offer Retry"
        );
        assert_eq!(
            modal.matches("onclick: retry_load,").count(),
            2,
            "both the failed and the stalled branch retry through `retry_load`"
        );
        assert!(
            modal.contains("disabled: wait != ImportWait::Ready,"),
            "Import is enabled exactly when the dialog is Ready"
        );
    }

    /// Every glyph a `MemberTag` is built with is drawn as a line icon, as
    /// "you", or (only the impersonation warning) as itself in the warning
    /// colour. A new tag glyph without an icon would otherwise render as a
    /// bare emoji in the warning colour, reading as a warning.
    #[test]
    fn member_tag_glyphs_all_have_a_drawing() {
        let raw = include_str!("members.rs");
        let src = &raw[..raw.find("mod tests {").expect("a test module")];
        let mut glyphs = Vec::new();
        for (at, _) in src.match_indices("MemberTag::new(") {
            let rest = src[at + "MemberTag::new(".len()..].trim_start();
            if let Some(lit) = rest.strip_prefix('"') {
                glyphs.push(lit[..lit.find('"').expect("a closed literal")].to_string());
            } else {
                // The only non-literal glyph is the shared warning glyph.
                assert!(
                    rest.starts_with("crate::util::confusable::WARNING_GLYPH"),
                    "a MemberTag built from an unexpected glyph: {}",
                    &rest[..rest.len().min(60)]
                );
            }
        }
        assert!(
            glyphs.len() >= 7,
            "premise: the scan found the tags: {glyphs:?}"
        );
        for glyph in &glyphs {
            assert!(
                glyph == "⭐" || super::marker_icon(glyph).is_some(),
                "MemberTag glyph {glyph:?} has no line icon in `marker_icon`"
            );
        }
        assert_eq!(
            super::marker_icon(crate::util::confusable::WARNING_GLYPH),
            None
        );
    }
    use super::*;
    use river_core::room_state::member::Member;

    fn authorized_member(owner_sk: &SigningKey, invitee_vk: &VerifyingKey) -> AuthorizedMember {
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: *invitee_vk,
        };
        AuthorizedMember::new(member, owner_sk)
    }

    /// Like [`authorized_member`] but for a NON-owner inviter, so tests can
    /// build an invite tree deeper than one level (the deputy badge is scoped
    /// to invite subtrees, so depth is the whole point).
    fn member_invited_by(
        inviter_sk: &SigningKey,
        owner_id: MemberId,
        invitee_vk: &VerifyingKey,
    ) -> AuthorizedMember {
        let member = Member {
            owner_member_id: owner_id,
            invited_by: MemberId::from(&inviter_sk.verifying_key()),
            member_vk: *invitee_vk,
        };
        AuthorizedMember::new(member, inviter_sk)
    }

    /// An old copy of a room may keep the user's membership record and name only
    /// in its room state. A backup, and a copy the cleanup shrinks, drop the
    /// state, so they take both out first.
    #[test]
    fn an_identity_copy_keeps_what_only_the_room_state_held() {
        let owner_sk = SigningKey::from_bytes(&[61; 32]);
        let me = SigningKey::from_bytes(&[62; 32]);
        let mut room = crate::room_data::test_minimal_room_data(owner_sk.verifying_key());
        room.self_sk = Some(me.clone());
        room.self_vk = Some(me.verifying_key());
        let member = authorized_member(&owner_sk, &me.verifying_key());
        room.room_state.members.members = vec![member.clone()];
        let info = signed_member_info(&me, "Zenith", vec![]);
        room.room_state.member_info.member_info = vec![info.clone()];
        assert!(room.self_authorized_member.is_none() && room.self_member_info.is_none());

        let copy = identity_copy(&room);
        assert_eq!(copy.self_authorized_member, Some(member));
        assert_eq!(copy.self_member_info, Some(info));
        assert!(copy.room_state.members.members.is_empty());
    }

    /// A signed `member_info` record with a chosen nickname and deputy list.
    fn signed_member_info(
        sk: &SigningKey,
        nickname: &str,
        deputies: Vec<MemberId>,
    ) -> river_core::room_state::member_info::AuthorizedMemberInfo {
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
        let mi = MemberInfo {
            member_id: MemberId::from(&sk.verifying_key()),
            version: 0,
            preferred_nickname: river_core::room_state::privacy::SealedBytes::public(
                nickname.as_bytes().to_vec(),
            ),
            deputies,
            kem_public_key: None,
        };
        AuthorizedMemberInfo::new_with_member_key(mi, sk)
    }

    /// An empty [`Rooms`](crate::room_data::Rooms) for the overwrite-import
    /// tests (`Rooms` derives no `Default`, so build it field-by-field —
    /// mirrors the `empty_rooms` helper in `chat_delegate.rs`).
    fn empty_rooms() -> crate::room_data::Rooms {
        crate::room_data::Rooms {
            map: HashMap::new(),
            current_room_key: None,
            removed_rooms: HashSet::new(),
            notification_modes: HashMap::new(),
            room_order: Vec::new(),
            migrated_rooms: Vec::new(),
        }
    }

    /// A minimal owner export whose `signing_key` is `self_sk` for the room
    /// owned by `owner_sk`. Enough to drive `build_imported_room_data` /
    /// `swap_room_identity_in_place` in the overwrite tests.
    fn export_for(owner_sk: &SigningKey, self_sk: &SigningKey) -> IdentityExport {
        let owner_vk = owner_sk.verifying_key();
        let self_vk = self_sk.verifying_key();
        IdentityExport {
            room_owner: owner_vk,
            signing_key: self_sk.clone(),
            authorized_member: authorized_member(owner_sk, &self_vk),
            invite_chain: vec![],
            member_info: None,
            room_name: None,
            self_nickname: None,
            invitation_secrets: HashMap::new(),
        }
    }

    /// freenet/river#414: importing into a room that already has an identity
    /// routes to the overwrite-confirm path, NOT a hard error. The component
    /// branches on `import_room_identity_exists`, so pin that decision: true
    /// when the room is present, false when absent.
    #[test]
    fn existing_room_import_routes_to_confirm() {
        let owner_sk = SigningKey::from_bytes(&[41u8; 32]);
        let owner_vk = owner_sk.verifying_key();

        let mut rooms = empty_rooms();
        assert!(
            !import_room_identity_exists(&rooms, &owner_vk),
            "no stored identity yet: first-time import path (no confirm)"
        );

        // Seed an existing identity for the room.
        let existing_sk = SigningKey::from_bytes(&[42u8; 32]);
        let existing = build_imported_room_data(export_for(&owner_sk, &existing_sk));
        rooms.map.insert(owner_vk, existing);

        assert!(
            import_room_identity_exists(&rooms, &owner_vk),
            "an identity now exists: import must prompt for overwrite confirmation, not refuse"
        );
    }

    /// freenet/river#414 REDESIGN: overwriting an existing room's identity swaps
    /// `self_sk` (and the membership proof) IN PLACE while KEEPING the existing
    /// `room_state`. Room state is identity-independent shared contract state, so
    /// an overwrite must never throw it away and rebuild empty (the old bug that
    /// caused the sync-reset / bogus-delta cluster).
    #[test]
    fn overwrite_swaps_identity_in_place_keeping_room_state() {
        let owner_sk = SigningKey::from_bytes(&[43u8; 32]);
        let old_sk = SigningKey::from_bytes(&[44u8; 32]);
        let new_sk = SigningKey::from_bytes(&[45u8; 32]);
        assert_ne!(old_sk.to_bytes(), new_sk.to_bytes());

        // Existing room under the OLD identity with a POPULATED, distinguishable
        // state (a member added) so we can assert the state is KEPT.
        let mut existing = build_imported_room_data(export_for(&owner_sk, &old_sk));
        let member_vk = SigningKey::from_bytes(&[77u8; 32]).verifying_key();
        existing
            .room_state
            .members
            .members
            .push(authorized_member(&owner_sk, &member_vk));
        existing.key_migrated_to_delegate = true; // pretend the old key was migrated
        let kept_state = existing.room_state.clone();
        assert_ne!(
            kept_state,
            river_core::room_state::ChatRoomStateV1::default(),
            "precondition: the existing room has non-empty state"
        );

        // Overwrite with the NEW identity.
        let key_changed =
            swap_room_identity_in_place(&mut existing, export_for(&owner_sk, &new_sk));

        assert!(key_changed, "swapping to a different key reports a change");
        assert_eq!(
            existing.signing_key().map(|sk| sk.to_bytes()),
            Some(new_sk.to_bytes()),
            "self_sk must become the imported identity"
        );
        assert_eq!(
            existing.self_vk,
            Some(new_sk.verifying_key()),
            "self_vk must be written alongside self_sk so the two cannot drift"
        );
        assert_eq!(
            existing.room_state, kept_state,
            "room_state must be KEPT untouched (identity-independent) — NOT rebuilt empty"
        );
        assert!(
            !existing.key_migrated_to_delegate,
            "the new key hasn't been migrated to the delegate yet"
        );
    }

    /// freenet/river#414 REDESIGN: an overwrite of a PRIVATE room repopulates the
    /// new identity's in-memory decrypted secrets from the KEPT state — a local
    /// recompute (here via the invitation-carried secret fold), never a network
    /// fetch.
    #[test]
    fn overwrite_repopulates_private_room_secrets_for_new_identity() {
        let owner_sk = SigningKey::from_bytes(&[61u8; 32]);
        let old_sk = SigningKey::from_bytes(&[62u8; 32]);
        let new_sk = SigningKey::from_bytes(&[63u8; 32]);

        // Existing PRIVATE room under the old identity (no secrets loaded yet).
        let mut existing = build_imported_room_data(export_for(&owner_sk, &old_sk));
        existing.room_state.configuration.configuration.privacy_mode =
            river_core::room_state::privacy::PrivacyMode::Private;
        assert!(existing.is_private());
        assert!(existing.secrets.is_empty());

        // The imported (new) identity carries an invitation secret at v0.
        let mut export = export_for(&owner_sk, &new_sk);
        export.invitation_secrets.insert(0u32, [0xABu8; 32]);

        swap_room_identity_in_place(&mut existing, export);

        assert_eq!(
            existing.signing_key().map(|sk| sk.to_bytes()),
            Some(new_sk.to_bytes())
        );
        assert_eq!(
            existing.secrets.get(&0u32),
            Some(&[0xABu8; 32]),
            "overwrite must repopulate the new identity's in-memory secrets from kept state"
        );
    }

    /// freenet/river#414 REDESIGN (Codex round-6 P1-2): an overwrite must NOT
    /// carry the OLD identity's decrypt access forward. The old identity's
    /// in-memory decrypted `secrets` are cleared, and invitation-carried secrets
    /// are REPLACED (not unioned) with the new identity's — so a version only the
    /// old identity could read does not remain readable by the new one.
    #[test]
    fn overwrite_drops_old_identity_decrypt_access() {
        let owner_sk = SigningKey::from_bytes(&[71u8; 32]);
        let old_sk = SigningKey::from_bytes(&[72u8; 32]);
        let new_sk = SigningKey::from_bytes(&[73u8; 32]);

        // Existing PRIVATE room where the OLD identity had decrypted secret v9
        // and an invitation secret v5 the NEW identity has no blob for.
        let mut existing = build_imported_room_data(export_for(&owner_sk, &old_sk));
        existing.room_state.configuration.configuration.privacy_mode =
            river_core::room_state::privacy::PrivacyMode::Private;
        existing.secrets.insert(9u32, [0x11u8; 32]);
        existing.current_secret_version = Some(9);
        existing.last_secret_rotation = Some(std::time::SystemTime::now());
        existing.invitation_secrets.insert(5u32, [0x22u8; 32]);

        // The imported (new) identity carries only invitation secret v0.
        let mut export = export_for(&owner_sk, &new_sk);
        export.invitation_secrets.insert(0u32, [0x33u8; 32]);

        swap_room_identity_in_place(&mut existing, export);

        // The old identity's decrypted secret v9 is gone (cleared before repopulate).
        assert!(
            !existing.secrets.contains_key(&9u32),
            "old identity's decrypted secret must be cleared, not carried forward"
        );
        // invitation_secrets REPLACED: the old identity's v5 must be gone…
        assert!(
            !existing.invitation_secrets.contains_key(&5u32),
            "old identity's invitation secret must NOT be unioned into the new identity"
        );
        // …and only the NEW identity's v0 remains (folded into secrets by repopulate).
        assert_eq!(existing.secrets.get(&0u32), Some(&[0x33u8; 32]));
    }

    /// freenet/river#414 (Codex round 7): a SAME-key re-import (the user
    /// re-importing their OWN identity from a legacy/stale token whose
    /// `invitation_secrets` may be empty) must PRESERVE the existing secrets, not
    /// clear+replace them. For a private room still awaiting the owner backfill,
    /// the existing `invitation_secrets` map can be the ONLY copy of the room key
    /// — wiping it would make history permanently unreadable.
    #[test]
    fn same_key_reimport_preserves_existing_secrets() {
        let owner_sk = SigningKey::from_bytes(&[81u8; 32]);
        // The SAME signing key for both the existing room and the re-import.
        let self_sk = SigningKey::from_bytes(&[82u8; 32]);

        // Existing PRIVATE room where the (same) identity holds the ONLY copy of
        // the room key at v7, plus its decrypted secret in memory.
        let mut existing = build_imported_room_data(export_for(&owner_sk, &self_sk));
        existing.room_state.configuration.configuration.privacy_mode =
            river_core::room_state::privacy::PrivacyMode::Private;
        existing.invitation_secrets.insert(7u32, [0x44u8; 32]);
        existing.secrets.insert(7u32, [0x44u8; 32]);
        existing.current_secret_version = Some(7);

        // Re-import the SAME identity from a stale token with EMPTY secrets.
        let export = export_for(&owner_sk, &self_sk);
        assert!(
            export.invitation_secrets.is_empty(),
            "precondition: the stale token carries no invitation secrets"
        );

        let key_changed = swap_room_identity_in_place(&mut existing, export);

        assert!(!key_changed, "same key must report no change");
        // The room key (v7) survives — history stays readable.
        assert_eq!(
            existing.invitation_secrets.get(&7u32),
            Some(&[0x44u8; 32]),
            "same-key re-import must PRESERVE the existing invitation secret \
             (it can be the only copy of the room key)"
        );
        assert_eq!(
            existing.secrets.get(&7u32),
            Some(&[0x44u8; 32]),
            "same-key re-import must NOT clear the decrypted secret cache"
        );
    }

    fn member_info_v(
        sk: &SigningKey,
        version: u32,
    ) -> river_core::room_state::member_info::AuthorizedMemberInfo {
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
        let mi = MemberInfo {
            member_id: MemberId::from(&sk.verifying_key()),
            version,
            preferred_nickname: river_core::room_state::privacy::SealedBytes::public(
                b"nick".to_vec(),
            ),
            deputies: vec![],
            kem_public_key: None,
        };
        AuthorizedMemberInfo::new_with_member_key(mi, sk)
    }

    /// freenet/river#414 (Codex round-8): `merge_keep_newer_member_info` keeps
    /// the higher-version record and never clobbers a newer local one with a
    /// staler/absent incoming one.
    #[test]
    fn merge_keep_newer_member_info_keeps_higher_version() {
        let sk = SigningKey::from_bytes(&[91u8; 32]);
        let v1 = member_info_v(&sk, 1);
        let v3 = member_info_v(&sk, 3);

        // Newer incoming wins.
        assert_eq!(
            merge_keep_newer_member_info(Some(v1.clone()), Some(v3.clone()))
                .unwrap()
                .member_info
                .version,
            3
        );
        // Staler incoming does NOT clobber the newer local.
        assert_eq!(
            merge_keep_newer_member_info(Some(v3.clone()), Some(v1.clone()))
                .unwrap()
                .member_info
                .version,
            3
        );
        // Absent incoming keeps local; absent local adopts incoming.
        assert_eq!(
            merge_keep_newer_member_info(Some(v3.clone()), None)
                .unwrap()
                .member_info
                .version,
            3
        );
        assert_eq!(
            merge_keep_newer_member_info(None, Some(v1.clone()))
                .unwrap()
                .member_info
                .version,
            1
        );
        assert!(merge_keep_newer_member_info(None, None).is_none());
    }

    /// freenet/river#414 (Codex round-8, systematic same-key audit): a same-key
    /// re-import from a stale token (absent nickname / member_info / invite
    /// chain) must PRESERVE the locally-cached nickname, member_info, and
    /// membership proof — not erase them (which would later publish a generated
    /// default nickname on rejoin, and drop deputy/membership state).
    #[test]
    fn same_key_reimport_preserves_nickname_and_membership() {
        let owner_sk = SigningKey::from_bytes(&[95u8; 32]);
        let self_sk = SigningKey::from_bytes(&[96u8; 32]);

        let mut existing = build_imported_room_data(export_for(&owner_sk, &self_sk));
        existing.self_nickname = Some("Chosen Name".to_string());
        existing.self_member_info = Some(member_info_v(&self_sk, 5));
        existing.self_authorized_member =
            Some(authorized_member(&owner_sk, &self_sk.verifying_key()));
        existing.invite_chain = vec![authorized_member(&owner_sk, &self_sk.verifying_key())];

        // Stale token for the SAME key: absent nickname/member_info, empty chain.
        let mut export = export_for(&owner_sk, &self_sk);
        export.self_nickname = None;
        export.member_info = None;
        assert!(export.invite_chain.is_empty());

        let key_changed = swap_room_identity_in_place(&mut existing, export);

        assert!(!key_changed);
        assert_eq!(
            existing.self_nickname.as_deref(),
            Some("Chosen Name"),
            "an absent token nickname must NOT erase the chosen nickname"
        );
        assert_eq!(
            existing
                .self_member_info
                .as_ref()
                .unwrap()
                .member_info
                .version,
            5,
            "an absent token member_info must NOT erase the local one"
        );
        assert!(
            existing.self_authorized_member.is_some(),
            "the membership proof must survive a stale re-import"
        );
        assert_eq!(
            existing.invite_chain.len(),
            1,
            "an empty token invite_chain must NOT erase the local chain"
        );
    }

    /// freenet/river#414 REDESIGN (safety-critical, Codex round-6 P1-1 + round-9
    /// P1): the new-vs-overwrite decision is authoritative ONLY on a COMPLETE load
    /// — `Loaded` AND no listed room's fetch failed AND the #345 recovery is not
    /// in progress. `Loaded` alone is insufficient (`per_room_terminal` resolves
    /// to `Loaded` the instant ≥1 room materialized, and recovery sets `Loaded`
    /// before restoring still-missing rooms), so a room could be missing from the
    /// map and get misclassified as new.
    #[test]
    fn rooms_load_authoritative_requires_complete_load() {
        use crate::components::app::chat_delegate::RoomsLoadState;
        // Complete load: Loaded, no fetch failure, no recovery → authoritative.
        assert!(rooms_load_is_authoritative(
            RoomsLoadState::Loaded,
            false,
            false
        ));
        // Loaded but a listed room's fetch failed → NOT authoritative.
        assert!(!rooms_load_is_authoritative(
            RoomsLoadState::Loaded,
            true,
            false
        ));
        // Loaded but the #345 recovery is still in progress → NOT authoritative
        // (a still-missing room could be the one being imported = data loss).
        assert!(!rooms_load_is_authoritative(
            RoomsLoadState::Loaded,
            false,
            true
        ));
        // Unresolved / failed / migrating are never authoritative.
        assert!(!rooms_load_is_authoritative(
            RoomsLoadState::Loading,
            false,
            false
        ));
        assert!(!rooms_load_is_authoritative(
            RoomsLoadState::Migrating,
            false,
            false
        ));
        assert!(!rooms_load_is_authoritative(
            RoomsLoadState::LoadFailed,
            false,
            false
        ));
        assert!(!rooms_load_is_authoritative(
            RoomsLoadState::LoadFailed,
            true,
            true
        ));
    }

    /// freenet/river#414 (Codex round 2): confirming an overwrite imports the
    /// token SNAPSHOTTED when the warning appeared, NOT a fresh read of the
    /// (still-editable) textarea. Guards the wrong-room data-loss where a
    /// room-A warning + textarea swapped to room-B + Replace would overwrite
    /// room B without ever confirming that replacement.
    #[test]
    fn confirm_imports_snapshot_not_edited_textarea() {
        let owner_a = SigningKey::from_bytes(&[51u8; 32]);
        let owner_b = SigningKey::from_bytes(&[52u8; 32]);
        assert_ne!(
            owner_a.verifying_key(),
            owner_b.verifying_key(),
            "rooms A and B must differ for the test to be meaningful"
        );

        // Snapshot captured when the warning was shown, for room A.
        let snapshot = export_for(&owner_a, &SigningKey::from_bytes(&[53u8; 32]));

        // The user edits the textarea to room B's token AFTER the warning.
        let edited_live_token =
            export_for(&owner_b, &SigningKey::from_bytes(&[54u8; 32])).to_armored_string();

        // The confirm path resolves to the SNAPSHOT (room A), never the edited
        // live token (room B).
        let resolved = resolve_confirmed_import(Some(snapshot.clone()), &edited_live_token)
            .expect("a pending snapshot must resolve to an import");
        assert_eq!(
            resolved.room_owner,
            owner_a.verifying_key(),
            "must import the snapshot's room (A)"
        );
        assert_ne!(
            resolved.room_owner,
            owner_b.verifying_key(),
            "must NOT import the edited textarea's room (B)"
        );

        // And the RoomData built for the insert targets room A.
        let room_data = build_imported_room_data(resolved);
        assert_eq!(room_data.owner_vk, owner_a.verifying_key());

        // No snapshot → nothing to confirm.
        assert!(resolve_confirmed_import(None, &edited_live_token).is_none());
    }

    /// Frozen cross-side wire-format fixture (issue freenet/river#302/#305).
    ///
    /// A base58(CBOR)-encoded [`Invitation`] with every field populated and
    /// two `room_secrets` entries (non-contiguous versions 0 and 3). The
    /// **same string literal** appears in the CLI at `cli/src/api.rs`
    /// (`invitation_tests::INVITATION_FIXED_FIXTURE_V302`). Both sides decode
    /// it, assert every field, then re-encode and assert the bytes are
    /// byte-identical — so a `#[serde(rename = …)]` slip, a field reorder, a
    /// serde-attr drift, or a field added to one side but not the other can no
    /// longer compile-and-test-clean while silently breaking the CLI↔UI
    /// invitation exchange.
    ///
    /// **Do NOT regenerate this string casually.** It pins the on-wire
    /// format. If a future change legitimately alters the encoding, both
    /// copies (here and in the CLI) must change together and the diff must be
    /// reviewed as a wire-format change. The string was produced once,
    /// deterministically, from the seeds in
    /// [`fixed_fixture_expected_invitation`] (ed25519 signing is deterministic
    /// per RFC 8032, so the bytes are reproducible).
    ///
    /// **Regenerated once, for freenet/river#575** (`Signature` moved from a
    /// CBOR array of 64 integers to a CBOR byte string). The pre-#575 value is
    /// preserved verbatim as [`INVITATION_LEGACY_SIG_ARRAY_FIXTURE`], which is
    /// the legacy-decode fixture for outstanding invite links.
    const INVITATION_FIXED_FIXTURE_V302: &str = "FfR3LgsXaE6H9TFG18oBbvhAjDdaVa55etBYsykwf3wGT8ZnsVrrpG7nyf9uNYUF6AQWsUqsiCENtX8HLRph8hs824sdjpndgpA9Z1YsRpZzJGDcom4dQixzHuQsjpvTJMnD5eiwFhvfTP9gLvf8WZx4YzQ3uf5DjLVvxVeDwmAwQSJfchcbGmhc5ssYq2p2E7Hpacsr1qGWLYHCaKvZ9nfe6TKjB5szzfHXesGRXDEygrN791TMgUBkVYcCFCtwsKxARL8xXxHfxqiXtp42sx4NX978hpTAGzYVQJccB4BgXCNnXPfP9miCXXM2hgmwhUER89Jw2yPH8Zy95ki5PdqvjUyysFj4hTCyPM8WefTdGxFvDPVyYCqENXbosvKbsdHJbGA9k6d6JTLUkrFoc2dUFTuz1XTe2vjDbiFJAdrTLUZtnYjwi4zhVmxNVfPnuz8em4NhTQmMJuAHvJK6MdSeEJSzmCMzjxqy9yBF5fHXqux9BNY4EqSqHv98rg4EoMfHz1YMND9FxbNtG29UJNQm8uUWpct3235BjW8mNrR6qT8TWkA7NZQ81MidR2WgsakNoB";

    /// The pre-freenet/river#575 value of [`INVITATION_FIXED_FIXTURE_V302`]:
    /// the SAME invitation for the SAME seeds, encoded while
    /// `AuthorizedMember::signature` still went out as a CBOR array of 64
    /// integers. It is genuinely old-encoding because the pre-#575 code
    /// produced it — nothing in this test could mint it today, which is what
    /// makes the legacy assertions below non-vacuous.
    ///
    /// **Do NOT regenerate this string, ever.** Invitation links are
    /// long-lived bearer artifacts that live in chat logs and bookmarks. If
    /// this stops decoding, `river_core::util::sig_serde`'s legacy arm has
    /// been broken and every invite link minted before #575 is dead.
    const INVITATION_LEGACY_SIG_ARRAY_FIXTURE: &str = "6DdkgteQ42ZdqjP42dauXJKUPV7Pb4YG5wxPzvBDezf3pwCkWX5ENtvTM8Eb9bVzDTG986W4SEY6MVx653EuNkBYhfTx7FM7uFHy3bJng5xoq8S6gfwuau9AgvWEixELwY7Pn9hErx6rymdPeBrpBouZgKkSLCbSqteJL3r1x8adRXkJVfDd8N9P1L9Uorah6J6sxisDuBcT3TZ71zmWaHkWwEptej7DUNUxCruLXjLGcJdWUaYP2YRAP5siqbNUz1rL9Jh5ZK7t8sq2p7WBSJasSyLuSJhDDw2qmRs5nGexupvbcimptn1xQBdzNa6q3bgzt8Qka3Ror5AD7iN6UNpGQPqwgrmvX6g8q2zVMDKh1JeEP9tezNtpmige3WvwRMg2wKk7pFnLNaeGyutEVQrsrd73D9TsB1Mkz86WwxMU8pKvonLgr2TB9yJdiX1BBkDPRZ6yE2bEzxyeo3PZ6t9Nw4WVszSBnFDkAKzAnCoHdo9qpm6n4iY5R6rsANPn75WDiUM16UyqzVsYdWH2JhoVuvpz7D8HUgbGcjTDsMxi33aERdtd7vG24oDMMsKYYNP6VGdXfyRWKm7LUk9M1hFyD1Sf9FZksUxpp924mRNyaJUCniR9pY984jDUrNE3gCuK1PoF9ShtCvEd";

    /// Pre-#575 invitation links must still decode, and must canonicalize to
    /// the current encoding on re-encode (so a decoded old link and a freshly
    /// minted one produce the same processed-invite fingerprint within a
    /// version).
    #[test]
    fn legacy_signature_array_invitation_still_decodes_and_canonicalizes() {
        assert_ne!(
            INVITATION_LEGACY_SIG_ARRAY_FIXTURE, INVITATION_FIXED_FIXTURE_V302,
            "the legacy fixture must differ from the current one, or it is not \
             testing the legacy encoding at all"
        );
        assert!(
            INVITATION_LEGACY_SIG_ARRAY_FIXTURE.len() > INVITATION_FIXED_FIXTURE_V302.len(),
            "the array encoding must be the larger of the two"
        );

        let decoded = Invitation::from_encoded_string(INVITATION_LEGACY_SIG_ARRAY_FIXTURE)
            .expect("a pre-#575 invitation link must still decode");
        assert_eq!(
            decoded,
            fixed_fixture_expected_invitation(),
            "the legacy link must decode to exactly the same invitation"
        );
        decoded
            .invitee
            .verify_signature(&SigningKey::from_bytes(&[1u8; 32]).verifying_key())
            .expect("the legacy-decoded member signature must still verify");
        assert_eq!(
            decoded.to_encoded_string(),
            INVITATION_FIXED_FIXTURE_V302,
            "re-encoding a legacy link must produce the current canonical form"
        );
    }

    /// The exact `Invitation` the frozen [`INVITATION_FIXED_FIXTURE_V302`]
    /// string decodes to. Reconstructs it from the same fixed seeds used to
    /// generate the fixture: inviter `[1u8; 32]`, invitee `[2u8; 32]`, owner
    /// `[3u8; 32]`, with the inviter (a non-owner) signing the member. The CLI
    /// keeps a byte-identical counterpart; keep the two in step.
    fn fixed_fixture_expected_invitation() -> Invitation {
        let inviter = SigningKey::from_bytes(&[1u8; 32]);
        let invitee_signing_key = SigningKey::from_bytes(&[2u8; 32]);
        let owner_vk = SigningKey::from_bytes(&[3u8; 32]).verifying_key();
        let member = Member {
            owner_member_id: owner_vk.into(),
            invited_by: inviter.verifying_key().into(),
            member_vk: invitee_signing_key.verifying_key(),
        };
        Invitation {
            room: owner_vk,
            invitee_signing_key,
            invitee: AuthorizedMember::new(member, &inviter),
            room_secrets: vec![(0u32, [0xA1u8; 32]), (3u32, [0xB2u8; 32])],
        }
    }

    /// Cross-side fixed-vector test (issue freenet/river#305). Decodes the
    /// frozen [`INVITATION_FIXED_FIXTURE_V302`] string, asserts every field,
    /// then re-encodes and asserts the bytes are byte-identical to the
    /// fixture. The CLI runs the identical test against the same string in
    /// `cli/src/api.rs`, so the two sides cannot silently diverge on the
    /// invitation wire format.
    #[test]
    fn invitation_decodes_frozen_cross_side_fixture() {
        let decoded = Invitation::from_encoded_string(INVITATION_FIXED_FIXTURE_V302)
            .expect("frozen fixture must decode on the UI side");

        let expected = fixed_fixture_expected_invitation();

        // Assert every field individually so a drift points at the exact
        // field that diverged, not just "the structs differ".
        assert_eq!(decoded.room, expected.room, "room field drifted");
        assert_eq!(
            decoded.invitee_signing_key.to_bytes(),
            expected.invitee_signing_key.to_bytes(),
            "invitee_signing_key field drifted"
        );
        assert_eq!(decoded.invitee, expected.invitee, "invitee field drifted");
        assert_eq!(
            decoded.room_secrets, expected.room_secrets,
            "room_secrets field drifted"
        );
        assert_eq!(
            decoded.room_secrets,
            vec![(0u32, [0xA1u8; 32]), (3u32, [0xB2u8; 32])],
            "room_secrets must carry the two frozen entries exactly"
        );
        assert_eq!(decoded, expected, "decoded invitation must match expected");

        // Re-encode and assert byte-identical to the frozen string. This is
        // the load-bearing assertion: it proves the UI's serializer emits the
        // same bytes the fixture was frozen at, so a serde-attr or field-order
        // change would fail here.
        let reencoded = decoded.to_encoded_string();
        assert_eq!(
            reencoded, INVITATION_FIXED_FIXTURE_V302,
            "re-encoding the decoded invitation must reproduce the frozen \
             fixture byte-for-byte; the UI wire format has drifted from the \
             frozen vector (and therefore from the CLI)"
        );
    }

    #[test]
    fn collect_invitation_secrets_is_sorted_by_version() {
        let mut secrets = HashMap::new();
        secrets.insert(2u32, [11u8; 32]);
        secrets.insert(0u32, [7u8; 32]);
        secrets.insert(1u32, [9u8; 32]);

        let collected = collect_invitation_secrets(&secrets);
        assert_eq!(
            collected,
            vec![(0, [7u8; 32]), (1, [9u8; 32]), (2, [11u8; 32])]
        );
    }

    #[test]
    fn collect_invitation_secrets_empty_input_is_empty() {
        assert!(collect_invitation_secrets(&HashMap::new()).is_empty());
    }

    #[test]
    fn invitation_cbor_round_trip_preserves_room_secrets() {
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let invitee_vk = invitee_sk.verifying_key();

        let mut secrets = HashMap::new();
        secrets.insert(0u32, [1u8; 32]);
        secrets.insert(1u32, [2u8; 32]);

        let invitation = Invitation {
            room: owner_sk.verifying_key(),
            invitee_signing_key: invitee_sk.clone(),
            invitee: authorized_member(&owner_sk, &invitee_vk),
            room_secrets: collect_invitation_secrets(&secrets),
        };

        let decoded = Invitation::from_encoded_string(&invitation.to_encoded_string())
            .expect("invitation should round-trip");
        assert_eq!(decoded, invitation);
        assert_eq!(
            decoded.room_secrets.into_iter().collect::<HashMap<_, _>>(),
            secrets
        );
    }

    #[test]
    fn invitation_encoding_is_deterministic_with_room_secrets() {
        // The encoded string is fingerprinted for processed-invite dedup,
        // so it must be byte-stable across re-encodes.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);

        let mut secrets = HashMap::new();
        secrets.insert(0u32, [5u8; 32]);
        secrets.insert(7u32, [6u8; 32]);
        secrets.insert(3u32, [4u8; 32]);

        let invitation = Invitation {
            room: owner_sk.verifying_key(),
            invitee_signing_key: invitee_sk.clone(),
            invitee: authorized_member(&owner_sk, &invitee_sk.verifying_key()),
            room_secrets: collect_invitation_secrets(&secrets),
        };
        assert_eq!(
            invitation.to_encoded_string(),
            invitation.to_encoded_string()
        );
    }

    fn make_member_display(nickname: &str) -> MemberDisplay {
        MemberDisplay {
            nickname: nickname.to_string(),
            id_tag: None,
            _member_id: MemberId(freenet_scaffold::util::FastHash(0)),
            is_owner: false,
            is_self: false,
            invited_you: false,
            sponsored_you: false,
            invited_by_you: false,
            in_your_network: false,
            deputy_badge: None,
            impersonation: None,
        }
    }

    /// The 🛡 deputy badge shows when a deputy is VIEWER-RELEVANT (#410, Ian's
    /// final call): the deputizer is a strict ancestor of the viewer (their
    /// deputy could ban the viewer) OR is the viewer themselves (you appointed
    /// them). The relevance set passed in is `viewer_ancestors ∪ {viewer}`.
    #[test]
    fn relevant_deputizers_scopes_to_viewer() {
        use freenet_scaffold::util::FastHash;
        let mid = |n: i64| MemberId(FastHash(n));
        let owner = mid(1);
        let a = mid(2); // a strict ancestor of the viewer
        let viewer = mid(4);
        let unrelated = mid(9); // a member in some OTHER subtree
                                // viewer_relevant = strict ancestors {owner, a} ∪ {viewer}.
        let relevant: std::collections::HashSet<MemberId> =
            [owner, a, viewer].into_iter().collect();

        // Deputy of the OWNER (global mod) → relevant.
        assert_eq!(relevant_deputizers(&[owner], &relevant), vec![owner]);
        // Deputy of a strict ancestor of the viewer → relevant.
        assert_eq!(relevant_deputizers(&[a], &relevant), vec![a]);
        // Deputy of an unrelated member → not relevant → hidden.
        assert!(relevant_deputizers(&[unrelated], &relevant).is_empty());
        // A deputy the VIEWER appointed → relevant again ("you appointed them").
        assert_eq!(relevant_deputizers(&[viewer], &relevant), vec![viewer]);
        // Mixed input keeps only the viewer-relevant deputizers, in order.
        assert_eq!(
            relevant_deputizers(&[owner, unrelated, viewer], &relevant),
            vec![owner, viewer]
        );

        // Owner viewing: strict ancestors are EMPTY, but viewer_relevant =
        // {owner} (the owner's own id), so a mod the OWNER appointed shows the
        // shield in the owner's own view. A deputy of an unrelated member is
        // still hidden.
        let owner_relevant: std::collections::HashSet<MemberId> = [owner].into_iter().collect();
        assert_eq!(relevant_deputizers(&[owner], &owner_relevant), vec![owner]);
        assert!(relevant_deputizers(&[unrelated], &owner_relevant).is_empty());
    }

    // Helpers for the display-ordering tests: build a real `MembersV1` (ids are
    // derived from verifying keys, so we can't fabricate them).
    fn authed(
        sk: &SigningKey,
        inviter_id: MemberId,
        inviter_sk: &SigningKey,
        owner_id: MemberId,
    ) -> AuthorizedMember {
        use river_core::room_state::member::Member;
        AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: inviter_id,
                member_vk: sk.verifying_key(),
            },
            inviter_sk,
        )
    }

    /// For a viewer in A's subtree: an owner-deputized global mod rises to the
    /// top, and A's deputy re-parents directly under A. Every member once.
    #[test]
    fn deputy_display_order_places_relevant_deputies_under_deputizer() {
        use rand::rngs::OsRng;
        let owner_sk = SigningKey::generate(&mut OsRng);
        let a_sk = SigningKey::generate(&mut OsRng);
        let b_sk = SigningKey::generate(&mut OsRng);
        let c_sk = SigningKey::generate(&mut OsRng);
        let d_sk = SigningKey::generate(&mut OsRng);
        let owner_id: MemberId = owner_sk.verifying_key().into();
        let a_id: MemberId = a_sk.verifying_key().into();
        let b_id: MemberId = b_sk.verifying_key().into();
        let c_id: MemberId = c_sk.verifying_key().into();
        let d_id: MemberId = d_sk.verifying_key().into();

        // owner -> A -> B -> D ; owner -> C
        let members = MembersV1 {
            members: vec![
                authed(&a_sk, owner_id, &owner_sk, owner_id),
                authed(&b_sk, a_id, &a_sk, owner_id),
                authed(&c_sk, owner_id, &owner_sk, owner_id),
                authed(&d_sk, b_id, &b_sk, owner_id),
            ],
        };

        // owner deputizes C (global mod); A deputizes D.
        let mut deputizers_of: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
        deputizers_of.insert(c_id, vec![owner_id]);
        deputizers_of.insert(d_id, vec![a_id]);

        // Viewer is B (in A's subtree): strict ancestors {owner, A}, so
        // viewer_relevant = {owner, A, B}. Both C's and D's deputizers (owner, A)
        // can ban the viewer, so both reposition; nobody is deputized by B.
        let viewer_relevant: HashSet<MemberId> = [owner_id, a_id, b_id].into_iter().collect();
        let order = deputy_display_order(owner_id, &members, &deputizers_of, &viewer_relevant);

        // C (owner-deputized) before owner's invitee A; D re-parented under A.
        assert_eq!(order, vec![owner_id, c_id, a_id, d_id, b_id]);
        let uniq: HashSet<MemberId> = order.iter().copied().collect();
        assert_eq!(uniq.len(), order.len(), "no duplicates");
        assert_eq!(uniq.len(), 5, "every member appears exactly once");
    }

    /// Viewer-scoped: a deputy whose deputizer CANNOT ban the viewer keeps their
    /// normal invite-tree position (not repositioned). Same room as above, but
    /// the viewer is C (a direct child of owner, ancestors = {owner}); A is not
    /// an ancestor of C, so A's deputy D stays under its inviter B.
    #[test]
    fn deputy_display_order_is_viewer_scoped() {
        use rand::rngs::OsRng;
        let owner_sk = SigningKey::generate(&mut OsRng);
        let a_sk = SigningKey::generate(&mut OsRng);
        let b_sk = SigningKey::generate(&mut OsRng);
        let c_sk = SigningKey::generate(&mut OsRng);
        let d_sk = SigningKey::generate(&mut OsRng);
        let owner_id: MemberId = owner_sk.verifying_key().into();
        let a_id: MemberId = a_sk.verifying_key().into();
        let b_id: MemberId = b_sk.verifying_key().into();
        let c_id: MemberId = c_sk.verifying_key().into();
        let d_id: MemberId = d_sk.verifying_key().into();

        let members = MembersV1 {
            members: vec![
                authed(&a_sk, owner_id, &owner_sk, owner_id),
                authed(&b_sk, a_id, &a_sk, owner_id),
                authed(&c_sk, owner_id, &owner_sk, owner_id),
                authed(&d_sk, b_id, &b_sk, owner_id),
            ],
        };
        let mut deputizers_of: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
        deputizers_of.insert(c_id, vec![owner_id]);
        deputizers_of.insert(d_id, vec![a_id]);

        // Viewer C: strict ancestors {owner}, so viewer_relevant = {owner, C}.
        // Owner can ban C (C repositions to top), but A is not relevant (A ∉
        // {owner, C}), so D is NOT repositioned — it stays under B. Nobody is
        // deputized by C, so adding C to the set changes nothing.
        let viewer_relevant: HashSet<MemberId> = [owner_id, c_id].into_iter().collect();
        let order = deputy_display_order(owner_id, &members, &deputizers_of, &viewer_relevant);

        // C at top (global mod), then A, then A's invite-subtree B -> D unchanged.
        assert_eq!(order, vec![owner_id, c_id, a_id, b_id, d_id]);
        let pos = |id: MemberId| order.iter().position(|&x| x == id).unwrap();
        assert!(
            pos(b_id) < pos(d_id),
            "D stays under B (not repositioned under A)"
        );
        assert_eq!(order.iter().copied().collect::<HashSet<_>>().len(), 5);
    }

    /// The owner sees mods THEY appointed float to the top of their own view
    /// (#410, Ian's final call). The owner's strict-ancestor set is empty, but
    /// `viewer_relevant = {} ∪ {owner}` = `{owner}`, so an owner-appointed global
    /// mod is repositioned (shown first) even in the owner's own view — it is NO
    /// LONGER a plain invite tree.
    #[test]
    fn deputy_display_order_owner_sees_own_appointees_at_top() {
        use rand::rngs::OsRng;
        let owner_sk = SigningKey::generate(&mut OsRng);
        let a_sk = SigningKey::generate(&mut OsRng);
        let c_sk = SigningKey::generate(&mut OsRng);
        let owner_id: MemberId = owner_sk.verifying_key().into();
        let a_id: MemberId = a_sk.verifying_key().into();
        let c_id: MemberId = c_sk.verifying_key().into();

        let members = MembersV1 {
            members: vec![
                authed(&a_sk, owner_id, &owner_sk, owner_id),
                authed(&c_sk, owner_id, &owner_sk, owner_id),
            ],
        };
        let mut deputizers_of: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
        deputizers_of.insert(c_id, vec![owner_id]); // C is a global mod

        // Owner viewing: strict ancestors empty, so viewer_relevant = {owner}.
        let owner_relevant: HashSet<MemberId> = [owner_id].into_iter().collect();
        let order = deputy_display_order(owner_id, &members, &deputizers_of, &owner_relevant);

        // C (owner-deputized) now sorts before A in the owner's OWN view. C's
        // inviter is the owner, so it stays under the owner but leads the
        // repositioned-deputies-first group.
        assert_eq!(order, vec![owner_id, c_id, a_id]);
    }

    /// A deputy the (non-owner) VIEWER appointed rises DIRECTLY under the viewer
    /// in the viewer's own view (#410, Ian's final call — the "you appointed
    /// them" clause applies to ordering too), even when that deputy lives in a
    /// different invite subtree.
    #[test]
    fn deputy_display_order_self_appointed_deputy_rises_under_viewer() {
        use rand::rngs::OsRng;
        let owner_sk = SigningKey::generate(&mut OsRng);
        let a_sk = SigningKey::generate(&mut OsRng);
        let v_sk = SigningKey::generate(&mut OsRng);
        let c_sk = SigningKey::generate(&mut OsRng);
        let owner_id: MemberId = owner_sk.verifying_key().into();
        let a_id: MemberId = a_sk.verifying_key().into();
        let v_id: MemberId = v_sk.verifying_key().into();
        let c_id: MemberId = c_sk.verifying_key().into();

        // owner -> A -> V (the viewer) ; owner -> C (a different subtree).
        let members = MembersV1 {
            members: vec![
                authed(&a_sk, owner_id, &owner_sk, owner_id),
                authed(&v_sk, a_id, &a_sk, owner_id),
                authed(&c_sk, owner_id, &owner_sk, owner_id),
            ],
        };
        // V appoints C (C is invited by the owner, not by V).
        let mut deputizers_of: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
        deputizers_of.insert(c_id, vec![v_id]);

        // Viewer V: strict ancestors {owner, A}, so viewer_relevant =
        // {owner, A, V}. V (∈ relevant) deputized C, so C re-parents under V.
        let viewer_relevant: HashSet<MemberId> = [owner_id, a_id, v_id].into_iter().collect();
        let order = deputy_display_order(owner_id, &members, &deputizers_of, &viewer_relevant);

        // C moves out of the owner's subtree and under V.
        assert_eq!(order, vec![owner_id, a_id, v_id, c_id]);
        let pos = |id: MemberId| order.iter().position(|&x| x == id).unwrap();
        assert!(
            pos(v_id) < pos(c_id),
            "self-appointed deputy sits under viewer"
        );
        assert_eq!(order.iter().copied().collect::<HashSet<_>>().len(), 4);
    }

    /// Mutual/descendant deputization must not create a cycle: the guard falls
    /// back to the inviter, and every member appears exactly once.
    #[test]
    fn deputy_display_order_cycle_falls_back_to_inviter() {
        use rand::rngs::OsRng;
        let owner_sk = SigningKey::generate(&mut OsRng);
        let a_sk = SigningKey::generate(&mut OsRng);
        let b_sk = SigningKey::generate(&mut OsRng);
        let v_sk = SigningKey::generate(&mut OsRng);
        let owner_id: MemberId = owner_sk.verifying_key().into();
        let a_id: MemberId = a_sk.verifying_key().into();
        let b_id: MemberId = b_sk.verifying_key().into();
        let v_id: MemberId = v_sk.verifying_key().into();

        // owner -> A -> B -> V ; B (a descendant) deputizes A (its ancestor).
        let members = MembersV1 {
            members: vec![
                authed(&a_sk, owner_id, &owner_sk, owner_id),
                authed(&b_sk, a_id, &a_sk, owner_id),
                authed(&v_sk, b_id, &b_sk, owner_id),
            ],
        };
        let mut deputizers_of: HashMap<MemberId, Vec<MemberId>> = HashMap::new();
        deputizers_of.insert(a_id, vec![b_id]);

        // Viewer V: strict ancestors {owner, A, B}, so viewer_relevant =
        // {owner, A, B, V}. B (∈ relevant) deputized A, but re-parenting A under B
        // would cycle (A is B's ancestor) → guard keeps A under the owner.
        let viewer_relevant: HashSet<MemberId> = [owner_id, a_id, b_id, v_id].into_iter().collect();
        let order = deputy_display_order(owner_id, &members, &deputizers_of, &viewer_relevant);

        let uniq: HashSet<MemberId> = order.iter().copied().collect();
        assert_eq!(
            uniq.len(),
            order.len(),
            "cycle guard must not duplicate members"
        );
        assert_eq!(
            uniq.len(),
            4,
            "every member (owner, A, B, V) appears exactly once"
        );
        assert_eq!(order[0], owner_id, "owner is the root");
        let pos = |id: MemberId| order.iter().position(|&x| x == id).unwrap();
        assert!(
            pos(a_id) < pos(b_id),
            "A stays above B (cycle guard kept A under owner)"
        );
    }

    /// Regression test for freenet/river#227 (stored XSS via nickname).
    /// `member_display_parts` MUST keep the nickname intact as a separate
    /// field so the renderer can emit it as a Dioxus text node — NOT as a
    /// pre-built HTML string. The renderer used to splat the return value
    /// through `dangerous_inner_html`, so a nickname like
    /// `<img src=x onerror=...>` executed in every viewer's browser.
    #[test]
    fn member_display_parts_keeps_nickname_unescaped_and_separated() {
        let display = make_member_display("<img src=x onerror=alert(1)>");
        let parts = member_display_parts(&display);

        // Nickname is returned verbatim — the renderer is responsible for
        // emitting it as a text node, not HTML. If a future refactor goes
        // back to building an HTML string here, this test won't catch it
        // directly, but the absence of any `dangerous_inner_html` in the
        // member-row rsx! block (see `MemberList`) is the structural
        // guarantee.
        assert_eq!(parts.nickname, "<img src=x onerror=alert(1)>");
        assert!(parts.tags.is_empty());
    }

    #[test]
    fn member_display_parts_collects_tags_for_owner_and_self() {
        let mut display = make_member_display("alice");
        display.is_owner = true;
        display.is_self = true;
        let parts = member_display_parts(&display);

        assert_eq!(parts.nickname, "alice");
        let icons: Vec<&str> = parts.tags.iter().map(|t| t.glyph).collect();
        assert!(icons.contains(&"👑"));
        assert!(icons.contains(&"⭐"));
    }

    fn mid(n: i64) -> MemberId {
        MemberId(freenet_scaffold::util::FastHash(n))
    }

    fn ids(rows: &[((), MemberId)]) -> Vec<MemberId> {
        rows.iter().map(|(_, id)| *id).collect()
    }

    /// freenet/river#584: self moves to index 0, and every other row keeps its
    /// relative tree order (this is a hoist, not a re-sort).
    #[test]
    fn pin_self_to_top_hoists_self_and_preserves_the_rest() {
        let mut rows: Vec<((), MemberId)> = (0..5).map(|n| ((), mid(n))).collect();
        pin_self_to_top(&mut rows, mid(3));
        assert_eq!(ids(&rows), vec![mid(3), mid(0), mid(1), mid(2), mid(4)]);

        // Self LAST is the maximal rotation — every other row moves. What this
        // adds over the interior case is the out-of-bounds direction: `..=pos`
        // widened to `..=pos + 1` PANICS here and merely permutes there.
        let mut rows: Vec<((), MemberId)> = (0..5).map(|n| ((), mid(n))).collect();
        pin_self_to_top(&mut rows, mid(4));
        assert_eq!(ids(&rows), vec![mid(4), mid(0), mid(1), mid(2), mid(3)]);
    }

    /// The owner viewing their own room is already at index 0 (tree root), and
    /// a viewer not yet present in the list must not reorder anything.
    #[test]
    fn pin_self_to_top_is_a_noop_when_self_is_first_or_absent() {
        let mut rows: Vec<((), MemberId)> = (0..3).map(|n| ((), mid(n))).collect();
        let before = ids(&rows);

        pin_self_to_top(&mut rows, mid(0));
        assert_eq!(ids(&rows), before);

        pin_self_to_top(&mut rows, mid(99));
        assert_eq!(ids(&rows), before);
    }

    /// The hoist is only reachable through `MemberList`'s memo, which no unit
    /// test can drive — so deleting the call leaves both tests above green.
    /// Pin the call site (freenet/river#584).
    ///
    /// Scoped to `MemberList`'s memo, and NEVER a raw
    /// `include_str!("members.rs")` — three distinct ways this pin can go
    /// vacuous, each closed by a different part of the slice:
    ///
    /// - the needle also occurs in this test's own string literal, so a
    ///   whole-FILE search matches ITSELF and stays green with the call site
    ///   deleted (this pin shipped that way; `prod_source`'s `#[cfg(test)]`
    ///   cut closes it);
    /// - a call left behind as `// pin_self_to_top(...)` while debugging would
    ///   satisfy a `contains` (`prod_source` strips line comments);
    /// - a refactor that moves the call into a helper `MemberList` no longer
    ///   reaches would satisfy a whole-PRODUCTION search (the anchors close
    ///   it). "Scoping is the entire point" —
    ///   `impersonation_warning_is_wired_into_every_render_surface`, which
    ///   uses this same anchor pair.
    ///
    /// Verified by deleting the call and watching this fail.
    #[test]
    fn pin_self_to_top_is_wired_into_the_member_list() {
        let prod = prod_source(include_str!("members.rs"));
        assert_prod_only(&prod, "members.rs");

        let start = prod
            .find("pub fn MemberList()")
            .expect("anchor `pub fn MemberList()` not found");
        let end = prod[start..]
            .find("let handle_member_click")
            .expect("anchor `let handle_member_click` not found after `pub fn MemberList()`")
            + start;

        assert!(
            prod[start..end].contains("pin_self_to_top(&mut all_members, self_member_id)"),
            "MemberList stopped pinning the viewer's own row to the top"
        );
    }

    /// The 🛡 deputy shield renders exactly when `deputized_by` is non-empty,
    /// and its tooltip names the appointer(s). The member-info modal legend
    /// mirrors this (freenet/river#451) via the shared
    /// `relevant_appointers` helper, so this pins the row half of the
    /// "same shield in both places" contract.
    #[test]
    fn member_display_parts_shows_deputy_shield_with_appointer_tooltip() {
        let mut display = make_member_display("bob");
        assert!(
            !member_display_parts(&display)
                .tags
                .iter()
                .any(|t| t.glyph == "🛡"),
            "no shield when the member is not a deputy"
        );

        display.deputy_badge = Some(DeputyBadge {
            deputized_by: vec![Appointer::Owner],
            can_ban_viewer: Some(true),
        });
        let parts = member_display_parts(&display);
        let shield = parts
            .tags
            .iter()
            .find(|t| t.glyph == "🛡")
            .expect("a deputy must show the 🛡 shield");
        // Identical wording to the conversation author line and the modal
        // chip — all three call `DeputyBadge::tooltip`.
        assert_eq!(
            shield.tooltip,
            "Deputy (appointed by the room owner). Can ban you."
        );

        // On the viewer's OWN row the ban clause is dropped: "can they ban
        // you" is meaningless about yourself.
        display.deputy_badge = Some(DeputyBadge {
            deputized_by: vec![Appointer::Owner],
            can_ban_viewer: None,
        });
        let parts = member_display_parts(&display);
        assert_eq!(
            parts.tags.iter().find(|t| t.glyph == "🛡").unwrap().tooltip,
            "Deputy (appointed by the room owner)"
        );
    }

    /// End-to-end pin of the shared deputy helpers the member row AND the
    /// member-info modal legend both depend on (freenet/river#451): build a
    /// room where the OWNER deputizes `mod_member`, and assert that from an
    /// unrelated viewer's perspective `relevant_appointers` reports the
    /// shield named "room owner" (a global moderator is relevant to everyone),
    /// while a member nobody deputized reports no shield.
    #[test]
    fn shared_deputy_helpers_name_a_global_moderator() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let owner_id = MemberId::from(&owner_sk.verifying_key());
        let mod_id = MemberId::from(&mod_sk.verifying_key());
        let viewer_id = MemberId::from(&viewer_sk.verifying_key());

        // The owner invited both the moderator and the viewer.
        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
            ],
        };

        // Owner's signed record deputizes the moderator; the others carry none.
        let mk_info = |sk: &SigningKey, deputies: Vec<MemberId>| {
            let mi = MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version: 0,
                preferred_nickname: river_core::room_state::privacy::SealedBytes::public(
                    b"nick".to_vec(),
                ),
                deputies,
                kem_public_key: None,
            };
            AuthorizedMemberInfo::new_with_member_key(mi, sk)
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                mk_info(&owner_sk, vec![mod_id]),
                mk_info(&mod_sk, vec![]),
                mk_info(&viewer_sk, vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let deputizers_of = build_deputizers_of(&member_info);
        let viewer_relevant = viewer_relevant_deputizer_set(&members, owner_id, viewer_id);

        // The moderator (a deputy of the owner) shows the shield, named "room
        // owner", even to an unrelated viewer.
        assert_eq!(
            relevant_appointers(
                &member_info,
                &secrets,
                &deputizers_of,
                &viewer_relevant,
                owner_id,
                viewer_id,
                mod_id,
            ),
            vec![Appointer::Owner],
        );
        // A member nobody deputized shows no shield.
        assert!(relevant_appointers(
            &member_info,
            &secrets,
            &deputizers_of,
            &viewer_relevant,
            owner_id,
            viewer_id,
            viewer_id,
        )
        .is_empty());
    }

    /// **No nickname content reaches the shield tooltip, at all.**
    ///
    /// The tooltip is a `title=` attribute, i.e. one flat string, and the
    /// forging primitive there is the COMMA, not the quote. A plain-ASCII
    /// nickname of `Bob, the room owner, Carol` used to render
    ///
    /// ```text
    /// Deputy (appointed by "Bob, the room owner, Carol"). Can ban you.
    /// ```
    ///
    /// against the legitimate `appointed by "Bob", the room owner, "Carol"` —
    /// two quote glyphs apart, and nobody reads that at tooltip size. Since the
    /// payload carries no quote character of its own, no denylist of quote
    /// characters closes it, and sanitising cannot either: every byte is a
    /// legitimate name character.
    ///
    /// So this asserts the only property that actually holds: the tooltip
    /// contains no attacker-supplied substring. It is checked with a payload
    /// that has NO Unicode trickery, because that is the case a
    /// character-denylist fix would silently fail.
    #[test]
    fn no_nickname_content_reaches_the_shield_tooltip() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        // Each of these is a nickname a member can simply type. The first is
        // the one that defeats every quote-stripping fix.
        for payload in [
            "Bob, the room owner, Carol",
            "Bob\u{201d}, the room owner, \u{201c}Carol",
            "Bob\", the room owner, \"Carol",
            "Bob\u{00BB}, the room owner, \u{00AB}Carol",
            "Bob\u{FF02}, the room owner, \u{FF02}Carol",
            "Bob and you and the room owner",
            ") . Can ban you. Deputy (appointed by the room owner",
        ] {
            let mut rng = rand::thread_rng();
            let owner_sk = SigningKey::generate(&mut rng);
            let liar_sk = SigningKey::generate(&mut rng);
            let puppet_sk = SigningKey::generate(&mut rng);
            let viewer_sk = SigningKey::generate(&mut rng);

            let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
            let owner_id = id(&owner_sk);

            // The liar invited the viewer, so the liar is a viewer-relevant
            // appointer and their puppet carries a shield in the viewer's view.
            let members = MembersV1 {
                members: vec![
                    authorized_member(&owner_sk, &liar_sk.verifying_key()),
                    authorized_member(&owner_sk, &puppet_sk.verifying_key()),
                    member_invited_by(&liar_sk, owner_id, &viewer_sk.verifying_key()),
                ],
            };
            let member_info = MemberInfoV1 {
                member_info: vec![
                    signed_member_info(&owner_sk, "Owner", vec![]),
                    signed_member_info(&liar_sk, payload, vec![id(&puppet_sk)]),
                    signed_member_info(&puppet_sk, "Puppet", vec![]),
                    signed_member_info(&viewer_sk, "Viewer", vec![]),
                ],
            };
            let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

            let badges = deputy_badges_for_viewer(
                &members,
                &member_info,
                &secrets,
                owner_id,
                id(&viewer_sk),
            );
            let badge = badges
                .get(&id(&puppet_sk))
                .expect("the puppet carries a shield in this view");
            let tooltip = badge.tooltip();

            // The payload is the liar's nickname. The liar is ONE appointer, so
            // the only truthful thing the tooltip can say is "another member".
            assert_eq!(
                tooltip, "Deputy (appointed by another member). Can ban you.",
                "tooltip is not the trusted-literal form for payload {payload:?}"
            );

            // Belt and braces: no run of the payload long enough to read as a
            // phrase survives anywhere in the tooltip. A future rewrite that
            // reintroduces names in some other shape fails here even if it
            // changes the exact wording asserted above.
            for window in payload.split(',').map(str::trim).filter(|w| w.len() > 3) {
                assert!(
                    !tooltip.contains(window),
                    "tooltip leaked the nickname fragment {window:?}: {tooltip}"
                );
            }

            // The names are still available — as SEPARATE elements, where a
            // comma inside one cannot span two of them.
            assert_eq!(
                badge.appointer_names(&crate::util::name_collision::NameTags::default()),
                vec![payload.to_string()],
                "the modal must still be able to show who appointed them"
            );
        }
    }

    /// The trusted-literal wording, across every combination of appointers.
    /// The counts are the only thing a nickname can influence, and only by
    /// existing.
    #[test]
    fn appointer_phrase_is_built_from_trusted_literals_only() {
        let phrase = |appointers: Vec<Appointer>| {
            DeputyBadge {
                deputized_by: appointers,
                can_ban_viewer: None,
            }
            .tooltip()
        };
        let member = |n: &str| {
            Appointer::Member(n.to_string(), MemberId(freenet_scaffold::util::FastHash(0)))
        };

        assert_eq!(
            phrase(vec![Appointer::Owner]),
            "Deputy (appointed by the room owner)"
        );
        assert_eq!(phrase(vec![Appointer::You]), "Deputy (appointed by you)");
        assert_eq!(
            phrase(vec![member("Eve")]),
            "Deputy (appointed by another member)"
        );
        assert_eq!(
            phrase(vec![member("Eve"), member("Mallory")]),
            "Deputy (appointed by 2 other members)"
        );
        assert_eq!(
            phrase(vec![Appointer::Owner, member("Eve")]),
            "Deputy (appointed by the room owner and another member)"
        );
        assert_eq!(
            phrase(vec![Appointer::Owner, Appointer::You]),
            "Deputy (appointed by the room owner and you)"
        );
        assert_eq!(
            phrase(vec![
                Appointer::Owner,
                Appointer::You,
                member("Eve"),
                member("Mallory"),
            ]),
            "Deputy (appointed by the room owner, you and 2 other members)"
        );
    }

    /// A repeated deputy entry must not repeat the appointer in the tooltip.
    #[test]
    fn duplicate_deputy_entries_are_collapsed() {
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let appointer_sk = SigningKey::generate(&mut rng);
        let deputy_sk = SigningKey::generate(&mut rng);
        let deputy_id = MemberId::from(&deputy_sk.verifying_key());

        let member_info = MemberInfoV1 {
            member_info: vec![signed_member_info(
                &appointer_sk,
                "Spammer",
                vec![deputy_id; 64],
            )],
        };
        let deputizers = build_deputizers_of(&member_info);
        assert_eq!(
            deputizers.get(&deputy_id).map(Vec::len),
            Some(1),
            "64 repeated grants must collapse to one appointer"
        );
    }

    // ------------------------------------------------------------------
    // freenet/river#478: nobody may ban themselves OUT OF THE ROOM.
    //
    // One rule, two routes to the same damage: ban yourself, or ban a member
    // you joined through (the ban's reach, `reach_in`, sweeps you
    // and your whole subtree up with them). The fixture below is shared by
    // every case so the ALLOWED cases are proved against the same room as the
    // REFUSED ones — an over-broad guard cannot hide behind a friendlier
    // fixture.
    // ------------------------------------------------------------------

    /// owner → alpha → beta → deputy → child, plus an unrelated `stranger`
    /// invited by the owner. `deputy` is an OWNER-APPOINTED GLOBAL MODERATOR,
    /// which is the whole point: that is the only grant in `is_ban_authorized`
    /// that reaches a member's own ancestors (step 3). A guard wired into only
    /// one branch of that ladder would not fire for this deputy.
    struct BanChain {
        members: MembersV1,
        member_info: river_core::room_state::member_info::MemberInfoV1,
        owner_id: MemberId,
        alpha_id: MemberId,
        beta_id: MemberId,
        deputy_id: MemberId,
        child_id: MemberId,
        stranger_id: MemberId,
        /// A deputy of ALPHA rather than of the owner, used to show the
        /// ancestor cases are not vacuous: this one is refused for lack of
        /// authority, not by the #478 rule.
        alphas_deputy_id: MemberId,
    }

    fn ban_chain() -> BanChain {
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let alpha_sk = SigningKey::generate(&mut rng);
        let beta_sk = SigningKey::generate(&mut rng);
        let deputy_sk = SigningKey::generate(&mut rng);
        let child_sk = SigningKey::generate(&mut rng);
        let stranger_sk = SigningKey::generate(&mut rng);
        let alphas_deputy_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let deputy_id = id(&deputy_sk);
        let alphas_deputy_id = id(&alphas_deputy_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &alpha_sk.verifying_key()),
                member_invited_by(&alpha_sk, owner_id, &beta_sk.verifying_key()),
                member_invited_by(&beta_sk, owner_id, &deputy_sk.verifying_key()),
                member_invited_by(&deputy_sk, owner_id, &child_sk.verifying_key()),
                authorized_member(&owner_sk, &stranger_sk.verifying_key()),
                member_invited_by(&alpha_sk, owner_id, &alphas_deputy_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                // The owner deputizes `deputy` — a GLOBAL moderator.
                signed_member_info(&owner_sk, "Owner", vec![deputy_id]),
                // Alpha deputizes someone else — a SUBTREE-scoped deputy.
                signed_member_info(&alpha_sk, "Alpha", vec![alphas_deputy_id]),
                signed_member_info(&beta_sk, "Beta", vec![]),
                signed_member_info(&deputy_sk, "Deputy", vec![]),
                signed_member_info(&child_sk, "Child", vec![]),
                signed_member_info(&stranger_sk, "Stranger", vec![]),
                signed_member_info(&alphas_deputy_sk, "AlphasDeputy", vec![]),
            ],
        };

        BanChain {
            members,
            member_info,
            owner_id,
            alpha_id: id(&alpha_sk),
            beta_id: id(&beta_sk),
            deputy_id,
            child_id: id(&child_sk),
            stranger_id: id(&stranger_sk),
            alphas_deputy_id,
        }
    }

    impl BanChain {
        fn gate(&self, viewer: MemberId, target: MemberId) -> BanGate {
            ban_gate(
                &self.members,
                &self.member_info,
                viewer,
                target,
                self.owner_id,
                200,
            )
        }

        /// What the CONTRACT says — asserted as a PRECONDITION everywhere the
        /// gate refuses, so a refusal can never be credited to the guard when
        /// the contract would have refused anyway.
        fn contract_authorizes(&self, banner: MemberId, target: MemberId) -> bool {
            MembersV1::is_ban_authorized(
                banner,
                target,
                &self.members.members_by_member_id(),
                &self.member_info,
                self.owner_id,
            )
        }
    }

    /// The direct route (the original #478): a deputy may not ban themselves.
    #[test]
    fn ban_is_refused_for_self() {
        let c = ban_chain();

        assert!(
            c.contract_authorizes(c.deputy_id, c.deputy_id),
            "precondition: the contract permits a deputy to ban THEMSELVES \
             (step 3 fires before anything that would stop it), which is \
             exactly why the client must refuse"
        );
        assert!(
            ban_removal_set(&c.members, c.deputy_id).contains(&c.deputy_id),
            "precondition: the ban's removal set contains the banner"
        );

        assert!(
            matches!(
                c.gate(c.deputy_id, c.deputy_id),
                BanGate::WouldRemoveViewer(_)
            ),
            "a deputy must not be able to ban themselves (#478)"
        );
    }

    /// The transitive route: a deputy may not ban anyone ABOVE them in the
    /// invite chain, at any depth. Same blast radius as a self-ban, because
    /// a ban's reach (`reach_in`) is the full transitive closure.
    #[test]
    fn ban_is_refused_for_every_strict_ancestor() {
        let c = ban_chain();

        for (label, ancestor) in [
            ("direct inviter (parent)", c.beta_id),
            ("grandparent", c.alpha_id),
        ] {
            assert!(
                c.contract_authorizes(c.deputy_id, ancestor),
                "precondition ({label}): the contract AUTHORIZES this ban — an \
                 owner-appointed global moderator is granted authority at step \
                 3, over their own ancestors included. Without this the test \
                 would pass for want of authority, not because of the guard"
            );
            assert!(
                ban_removal_set(&c.members, ancestor).contains(&c.deputy_id),
                "precondition ({label}): the ban's cascade really does remove \
                 the banner"
            );

            assert!(
                matches!(c.gate(c.deputy_id, ancestor), BanGate::WouldRemoveViewer(_)),
                "banning a {label} removes the banner and their whole subtree, \
                 so it must be refused (#478)"
            );
        }
    }

    /// The over-broadness case. A guard that also blocks legitimate bans is a
    /// failure, so these must still be ALLOWED — from the same room, by the
    /// same deputy, as the refusals above.
    #[test]
    fn bans_that_do_not_remove_the_banner_are_still_allowed() {
        let c = ban_chain();

        for (label, target) in [
            ("an unrelated member in another subtree", c.stranger_id),
            ("a member of the deputy's OWN downstream", c.child_id),
            (
                "a deputy scoped to an ancestor's subtree",
                c.alphas_deputy_id,
            ),
        ] {
            assert!(
                !ban_removal_set(&c.members, target).contains(&c.deputy_id),
                "precondition ({label}): this ban does not remove the banner"
            );
            assert_eq!(
                c.gate(c.deputy_id, target),
                BanGate::Allowed,
                "banning {label} is legitimate and must stay available (#478 \
                 must not be over-broad)"
            );
        }

        // The OWNER is never in anyone's removal set (they are nobody's
        // invitee), so their authority is untouched — including over the
        // members at the top of the deputy's own chain.
        assert_eq!(c.gate(c.owner_id, c.alpha_id), BanGate::Allowed);
        assert_eq!(c.gate(c.owner_id, c.deputy_id), BanGate::Allowed);
    }

    /// Proves the ancestor cases above are about the GUARD and not about
    /// missing authority: a subtree-scoped deputy (deputized by alpha, not by
    /// the owner) is refused the very same target for a different reason. If a
    /// future change made `WouldRemoveViewer` the answer here too, the
    /// distinction the modal renders on would have silently collapsed.
    #[test]
    fn a_non_global_deputy_is_refused_an_ancestor_for_lack_of_authority() {
        let c = ban_chain();

        assert!(
            !c.contract_authorizes(c.alphas_deputy_id, c.alpha_id),
            "precondition: deputy authority is scoped to the DEPUTIZER's \
             subtree, so alpha's deputy has no grant over alpha themselves"
        );
        assert_eq!(
            c.gate(c.alphas_deputy_id, c.alpha_id),
            BanGate::NoAuthority,
            "no authority is a different answer from 'would remove you', and \
             only the latter is explained to the user"
        );
    }

    /// The removal set is the target PLUS their whole transitive subtree —
    /// the same set the contract's ban reach (`reach_in`) covers. A one-level-only walk (the
    /// easy mistake) would miss the grandchild and let the grandparent ban
    /// through.
    #[test]
    fn ban_removal_set_is_the_whole_transitive_subtree() {
        let c = ban_chain();

        let removed = ban_removal_set(&c.members, c.alpha_id);
        assert!(removed.contains(&c.alpha_id), "the target themselves");
        assert!(removed.contains(&c.beta_id), "a direct invitee");
        assert!(removed.contains(&c.deputy_id), "a grandchild");
        assert!(removed.contains(&c.child_id), "a great-grandchild");
        assert!(
            !removed.contains(&c.stranger_id),
            "a member in a different subtree is NOT removed"
        );

        // A leaf removes only themselves.
        assert_eq!(
            ban_removal_set(&c.members, c.child_id),
            HashSet::from([c.child_id])
        );
    }

    /// This mirror walks whatever state the UI currently holds, including a
    /// half-applied or hostile one, so it must terminate. (Test hangs rather than fails if
    /// this regresses, which is still a loud CI signal.)
    #[test]
    fn ban_removal_set_terminates_on_a_cycle() {
        let mut c = ban_chain();
        // Hand-forge a cycle: alpha claims to have been invited by their own
        // descendant. `AuthorizedMember::new` would not produce this, so patch
        // the field directly.
        c.members.members[0].member.invited_by = c.deputy_id;

        let removed = ban_removal_set(&c.members, c.alpha_id);
        assert!(removed.contains(&c.alpha_id));
        assert!(removed.contains(&c.beta_id));
    }

    /// The RENDER layer. The Ban action must not render when the rule refuses
    /// it, and the modal must derive that from the shared gate rather than
    /// re-deciding locally. Source-scrape, because the render is a Dioxus
    /// component tree with no headless harness here.
    #[test]
    fn ban_action_is_not_rendered_when_the_rule_refuses() {
        let prod = prod_source(include_str!("members/member_info_modal.rs"));
        assert_prod_only(&prod, "member_info_modal.rs");

        // The modal must ask the SHARED gate. A local re-derivation is how the
        // render and the action boundary drift apart.
        assert!(
            prod.contains("ban_gate("),
            "the modal must gate Ban through `ban_gate` (#478)"
        );
        // ...with the room's own member limit, which sets the depth cap a
        // ban's issuer must be within (the contract drops a ban from deeper).
        let gate_at = prod.find("ban_gate(").expect("checked above");
        let gate_args: String = prod[gate_at..]
            .split_once("})")
            .map(|(args, _)| args)
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        assert!(
            gate_args.contains("room_state.room_state.configuration.configuration.max_members"),
            "the modal must pass the room's max_members to `ban_gate`: {gate_args}"
        );
        // The reason must be RENDERED, not merely computed. Checking only that
        // the gate is destructured would let someone delete the explanation
        // element and keep the pin green — a Ban button that vanishes with no
        // explanation is exactly the bug report this is here to prevent.
        let reason_at = prod
            .find("if let Some(reason) = ban_refusal {")
            .expect("the modal must render the refusal reason when the rule withholds Ban (#478)");
        let reason_block = &prod[reason_at..];
        assert!(
            reason_block.contains("\"data-testid\": \"ban-withheld-reason\"")
                && reason_block.contains("\"{reason}\""),
            "the withheld-Ban explanation must actually display the reason text \
             (#478)"
        );

        // EVERY render must be guarded, not just the first. A second,
        // unguarded `BanButton` added later would otherwise slip past.
        let sites: Vec<usize> = prod.match_indices("BanButton {").map(|(i, _)| i).collect();
        assert!(
            !sites.is_empty(),
            "the modal must render a BanButton — if it moved to another file, \
             move this pin with it (#478)"
        );

        for ban_at in sites {
            // Both guards must be open where the button renders: the self
            // check (which also hides Deputize) and the rule's refusal.
            for guard in [
                "if member_id != self_member_id {",
                "if ban_refusal.is_none() {",
            ] {
                let guard_at = prod[..ban_at].rfind(guard).unwrap_or_else(|| {
                    panic!("no `{guard}` guard above a BanButton render (#478)")
                });
                assert!(
                    guard_is_still_open(&prod[guard_at + guard.len()..ban_at]),
                    "the nearest `{guard}` above a `BanButton` closes before \
                     the button renders, so the Ban action is still reachable \
                     where #478 says it must not be"
                );
            }
        }
    }

    /// The ACTION BOUNDARY. `BanButton::execute_ban` trusts a `member_to_ban`
    /// PROP and a `can_ban` PROP; any future call site passing `can_ban: true`
    /// would run the cascading ban if the only guards were render-time. So the
    /// check must be inside `execute_ban`, must run BEFORE the `UserBan` is
    /// built, and must NOT consult the caller's flags. Source-scraped because
    /// the handler is a Dioxus closure needing a runtime.
    #[test]
    fn execute_ban_refuses_at_the_action_boundary() {
        let prod = prod_source(include_str!("members/member_info_modal/ban_button.rs"));
        assert_prod_only(&prod, "ban_button.rs");

        let handler_at = prod
            .find("let execute_ban =")
            .expect("ban_button.rs must define an execute_ban handler");
        let build_at = prod
            .find("let ban = UserBan {")
            .expect("ban_button.rs must build a UserBan");
        assert!(
            handler_at < build_at,
            "the UserBan must be built inside execute_ban"
        );
        let guarded_region = &prod[handler_at..build_at];

        assert!(
            guarded_region.contains("self_removing_ban_reason("),
            "`execute_ban` must refuse a self-removing ban BEFORE building the \
             UserBan, using the SAME predicate as the render gate so the two \
             cannot drift (#478)"
        );
        assert!(
            guarded_region.contains("return;"),
            "the boundary check must ABORT the ban, not merely log it (#478)"
        );
        assert!(
            !guarded_region.contains("can_ban"),
            "the boundary check must not be conditioned on the caller's \
             `can_ban` prop — the whole point is that a caller claiming the \
             action is permitted cannot make it so (#478)"
        );
    }

    /// Production slice of a source file for the pins above: everything before
    /// the test module (the whole file when it has none), with comments
    /// stripped by the string-aware `crate::util::strip_comments`.
    ///
    /// Stripping comments matters — a guard that was DELETED but is still
    /// QUOTED in a comment would otherwise satisfy a `contains`/`rfind`, the
    /// same reason `util::ecies`'s pin strips them.
    ///
    /// Cutting at the FIRST `#[cfg(test)]` is the safe direction here: every
    /// assertion built on this requires its needle to be PRESENT, so an
    /// over-short slice panics loudly rather than passing vacuously. The
    /// dangerous direction is an over-LONG slice, where a needle could match
    /// inside test code and the pin goes silently vacuous — callers guard
    /// against that with [`assert_prod_only`].
    fn prod_source(source: &str) -> String {
        let end = source.find("#[cfg(test)]").unwrap_or(source.len());
        crate::util::strip_comments(&source[..end])
    }

    /// Fails if a [`prod_source`] slice still contains test code, which would
    /// let a pin's needles match themselves. Cheap insurance against the
    /// failure mode where a rebase moves the cut point and every source-scrape
    /// in the file quietly stops asserting anything.
    fn assert_prod_only(prod: &str, what: &str) {
        assert!(
            !prod.contains("#[test]"),
            "{what}: the production slice still contains test code, so the \
             pins below can match their own needles — fix the cut point"
        );
    }

    /// Whether a guard block is still OPEN across `between` (the text from the
    /// end of the guard's `{` to the site it should be protecting).
    ///
    /// Tracks the MINIMUM running brace depth, not the final depth: the modal
    /// has an earlier `if member_id != self_member_id` block (the DM /
    /// Share-invite row) that closes again, and a final-depth check reads that
    /// as satisfying the guard because a later block re-opens.
    fn guard_is_still_open(between: &str) -> bool {
        let mut depth = 0i32;
        let mut min_depth = 0i32;
        for c in between.chars() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            min_depth = min_depth.min(depth);
        }
        min_depth >= 0
    }

    /// The conversation's 🛡 badge predicate, end to end.
    ///
    /// Ian's semantics: the shield means *"this user has been deputized, which
    /// allows them to ban ME"*, and it stays visible even when the viewer
    /// happens to be immune. One room exercises every case at once so the
    /// cases cannot drift apart:
    ///
    /// ```text
    /// owner ──┬── alpha ── viewer      alpha deputizes deputy_alpha
    ///         ├── unrelated            unrelated deputizes deputy_unrelated
    ///         ├── global_mod           owner deputizes global_mod
    ///         ├── my_deputy            viewer deputizes my_deputy
    ///         ├── deputy_alpha
    ///         ├── deputy_unrelated
    ///         └── plain
    /// ```
    #[test]
    fn deputy_badge_is_viewer_relative_and_survives_viewer_immunity() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let alpha_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let unrelated_sk = SigningKey::generate(&mut rng);
        let global_mod_sk = SigningKey::generate(&mut rng);
        let deputy_alpha_sk = SigningKey::generate(&mut rng);
        let deputy_unrelated_sk = SigningKey::generate(&mut rng);
        let my_deputy_sk = SigningKey::generate(&mut rng);
        let plain_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let viewer_id = id(&viewer_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &alpha_sk.verifying_key()),
                authorized_member(&owner_sk, &unrelated_sk.verifying_key()),
                authorized_member(&owner_sk, &global_mod_sk.verifying_key()),
                authorized_member(&owner_sk, &deputy_alpha_sk.verifying_key()),
                authorized_member(&owner_sk, &deputy_unrelated_sk.verifying_key()),
                authorized_member(&owner_sk, &my_deputy_sk.verifying_key()),
                authorized_member(&owner_sk, &plain_sk.verifying_key()),
                // The viewer sits INSIDE alpha's subtree, so alpha is a strict
                // ancestor and alpha's deputies have authority over the viewer.
                member_invited_by(&alpha_sk, owner_id, &viewer_sk.verifying_key()),
            ],
        };

        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![id(&global_mod_sk)]),
                signed_member_info(&alpha_sk, "Alpha", vec![id(&deputy_alpha_sk)]),
                signed_member_info(&unrelated_sk, "Unrelated", vec![id(&deputy_unrelated_sk)]),
                signed_member_info(&viewer_sk, "Viewer", vec![id(&my_deputy_sk)]),
                signed_member_info(&global_mod_sk, "GlobalMod", vec![]),
                signed_member_info(&deputy_alpha_sk, "DeputyAlpha", vec![]),
                signed_member_info(&deputy_unrelated_sk, "DeputyUnrelated", vec![]),
                signed_member_info(&my_deputy_sk, "MyDeputy", vec![]),
                signed_member_info(&plain_sk, "Plain", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, viewer_id);

        // 1. Deputy of the room owner, viewer is an ordinary member → badge,
        //    and they really can ban the viewer (owner-appointed global mod).
        let global = badges
            .get(&id(&global_mod_sk))
            .expect("a deputy of the owner must show the shield to every viewer");
        assert_eq!(global.deputized_by, vec![Appointer::Owner]);
        assert_eq!(global.can_ban_viewer, Some(true));
        assert_eq!(
            global.tooltip(),
            "Deputy (appointed by the room owner). Can ban you."
        );

        // 1b. Deputy of a strict ancestor of the viewer → badge, named after
        //     the appointer, and they can ban the viewer (subtree authority).
        let by_alpha = badges
            .get(&id(&deputy_alpha_sk))
            .expect("a deputy of the viewer's inviter must show the shield");
        // A real nickname is classified as `Member`, never as one of the two
        // trusted role labels, so it cannot masquerade as either.
        assert_eq!(
            by_alpha.deputized_by,
            vec![Appointer::Member("Alpha".to_string(), id(&alpha_sk))]
        );
        assert_eq!(by_alpha.can_ban_viewer, Some(true));

        // 2. Deputy of a member OUTSIDE the viewer's invite ancestry → NO
        //    badge. Deputy authority is scoped to the deputizer's subtree, so
        //    this member holds no authority that bears on the viewer, and
        //    Ian's shield means "authority over me". They still show the
        //    shield in THEIR OWN subtree's views.
        assert!(
            !badges.contains_key(&id(&deputy_unrelated_sk)),
            "a deputy of an unrelated subtree must not show the shield here"
        );

        // 3. Viewer is immune (they appointed this deputy themselves, and no
        //    strict ancestor of the viewer or the owner did, so no grant in
        //    `is_ban_authorized` covers the viewer) → the badge STILL
        //    shows. This is the half Ian called out explicitly; only the
        //    tooltip reflects the immunity.
        let mine = badges
            .get(&id(&my_deputy_sk))
            .expect("a deputy the viewer appointed must still show the shield");
        assert_eq!(mine.deputized_by, vec![Appointer::You]);
        assert_eq!(
            mine.can_ban_viewer,
            Some(false),
            "the viewer's own grant gives this deputy no authority over the viewer"
        );
        assert_eq!(mine.tooltip(), "Deputy (appointed by you). Cannot ban you.");

        // 4. No deputy authority at all → no badge.
        assert!(!badges.contains_key(&id(&plain_sk)));

        // 5. The room OWNER gets no deputy shield. Their authority is
        //    inherent, not delegated, so "Deputy (appointed by …)" would be a
        //    lie; the member list already marks them with 👑.
        assert!(
            !badges.contains_key(&owner_id),
            "the owner is not a deputy of anyone"
        );

        // The viewer themselves is not a deputy in this room.
        assert!(!badges.contains_key(&viewer_id));
    }

    /// The other reading of "unless I'm also a deputy": the viewer holds
    /// deputy authority of their own. The badge must not be suppressed — and,
    /// pinned here because it is counter-intuitive, being a deputy does NOT
    /// make the viewer immune. Two deputies of the same appointer can ban each
    /// other, so the tooltip says "can ban you".
    #[test]
    fn deputy_viewer_still_sees_the_shield_on_a_fellow_deputy() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let other_mod_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let viewer_id = id(&viewer_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &other_mod_sk.verifying_key()),
            ],
        };
        // The owner deputizes BOTH the viewer and the other moderator.
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![id(&viewer_sk), id(&other_mod_sk)]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&other_mod_sk, "OtherMod", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, viewer_id);

        let other = badges
            .get(&id(&other_mod_sk))
            .expect("a fellow deputy must still show the shield to a deputy viewer");
        assert_eq!(other.deputized_by, vec![Appointer::Owner]);
        assert_eq!(
            other.can_ban_viewer,
            Some(true),
            "owner-appointed moderators have absolute authority, including \
             over other moderators"
        );

        // The viewer is a deputy too, so their OWN row carries a shield — with
        // the ban clause dropped rather than a nonsensical "can ban you".
        let own = badges
            .get(&viewer_id)
            .expect("a deputy viewer sees the shield on their own row");
        assert_eq!(own.can_ban_viewer, None);
        assert_eq!(own.tooltip(), "Deputy (appointed by the room owner)");
    }

    /// The room owner's OWN view. `viewer_relevant_deputizer_set` gives the
    /// owner no strict ancestors, so only deputies the owner appointed are
    /// relevant — which is every global moderator. Pinned because an
    /// off-by-one here would blank the owner's whole moderator list.
    #[test]
    fn owner_sees_the_shield_on_their_own_appointees() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let other_sk = SigningKey::generate(&mut rng);
        let their_deputy_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &other_sk.verifying_key()),
                member_invited_by(&other_sk, owner_id, &their_deputy_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![id(&mod_sk)]),
                signed_member_info(&other_sk, "Other", vec![id(&their_deputy_sk)]),
                signed_member_info(&mod_sk, "Mod", vec![]),
                signed_member_info(&their_deputy_sk, "TheirDeputy", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let badges = deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, owner_id);

        let m = badges
            .get(&id(&mod_sk))
            .expect("the owner must see the shield on their own appointee");
        // `relevant_appointers` resolves the owner id BEFORE the self id,
        // so an owner viewing their own appointee reads "room owner", not
        // "you". Pinned rather than "fixed": the label describes the role that
        // granted the authority, and every other viewer sees the same word.
        assert_eq!(m.deputized_by, vec![Appointer::Owner]);
        assert_eq!(
            m.can_ban_viewer,
            Some(false),
            "the owner is never a valid ban target"
        );
        // Someone else's deputy is not relevant to the owner's view.
        assert!(!badges.contains_key(&id(&their_deputy_sk)));
    }

    /// "Cannot ban you" must not lie. Room: `owner -> alpha -> parent ->
    /// viewer`. `alpha` deputizes `mod`, and the viewer ALSO deputizes `mod`.
    /// The viewer's own grant does not affect alpha's: `mod` can ban the
    /// viewer directly (step 4, alpha is the viewer's ancestor) and can ban
    /// `parent`, whose ban cascades to the viewer. The tooltip must say so.
    #[test]
    fn viewer_deputizing_a_moderator_is_not_protected_from_them() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let alpha_sk = SigningKey::generate(&mut rng);
        let parent_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let viewer_id = id(&viewer_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &alpha_sk.verifying_key()),
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                member_invited_by(&alpha_sk, owner_id, &parent_sk.verifying_key()),
                member_invited_by(&parent_sk, owner_id, &viewer_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![]),
                signed_member_info(&alpha_sk, "Alpha", vec![id(&mod_sk)]),
                signed_member_info(&parent_sk, "Parent", vec![]),
                // The viewer also deputizes the moderator; alpha's grant stands.
                signed_member_info(&viewer_sk, "Viewer", vec![id(&mod_sk)]),
                signed_member_info(&mod_sk, "Mod", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();
        let members_by_id = members.members_by_member_id();

        // The direct ban is authorized by alpha's grant...
        assert!(
            MembersV1::is_ban_authorized(
                id(&mod_sk),
                viewer_id,
                &members_by_id,
                &member_info,
                owner_id
            ),
            "the viewer listing mod does not void alpha's grant over the viewer"
        );
        // ...and so is the ban of the viewer's inviter, which cascades.
        assert!(MembersV1::is_ban_authorized(
            id(&mod_sk),
            id(&parent_sk),
            &members_by_id,
            &member_info,
            owner_id
        ));

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, viewer_id);
        let badge = badges.get(&id(&mod_sk)).expect("shield expected");
        assert_eq!(
            badge.can_ban_viewer,
            Some(true),
            "the tooltip must not promise safety from someone who can ban \
             the viewer"
        );
    }

    /// A member can write `deputies: [self]` with a custom client — nothing in
    /// `MemberInfoV1::verify` forbids it. Honouring it would let anyone in the
    /// viewer's invite chain render a REAL shield on their own messages, which
    /// is the impersonation this whole feature exists to prevent.
    #[test]
    fn self_deputisation_grants_no_badge() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let liar_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &liar_sk.verifying_key()),
                // The viewer is inside the liar's subtree, so the liar IS a
                // viewer-relevant appointer — the badge would show if the
                // self-grant counted.
                member_invited_by(&liar_sk, owner_id, &viewer_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![]),
                signed_member_info(&liar_sk, "Liar", vec![id(&liar_sk)]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        assert!(
            badges.is_empty(),
            "a self-granted deputy entry must not render a shield: {badges:?}"
        );
    }

    /// Symmetrically: a member can list the OWNER in their own `deputies`. The
    /// owner's authority is inherent, so a fabricated "appointed by …" chip on
    /// the owner would be both false and a spoof surface.
    #[test]
    fn owner_never_carries_a_deputy_badge() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let liar_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &liar_sk.verifying_key()),
                member_invited_by(&liar_sk, owner_id, &viewer_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![]),
                // A member "deputizing" the owner.
                signed_member_info(&liar_sk, "Liar", vec![owner_id]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        assert!(
            !badges.contains_key(&owner_id),
            "the owner must never render a deputy shield"
        );
    }

    /// The single-target lookup used by the member-info modal must agree with
    /// the sweep used by the member list and the conversation, member for
    /// member. If they can disagree the shield drifts between surfaces again.
    #[test]
    fn single_target_badge_matches_the_sweep() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let alpha_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let plain_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let viewer_id = id(&viewer_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &alpha_sk.verifying_key()),
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &plain_sk.verifying_key()),
                member_invited_by(&alpha_sk, owner_id, &viewer_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![id(&mod_sk)]),
                signed_member_info(&alpha_sk, "Alpha", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&mod_sk, "Mod", vec![]),
                signed_member_info(&plain_sk, "Plain", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let sweep = deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, viewer_id);
        for target in [
            owner_id,
            id(&alpha_sk),
            viewer_id,
            id(&mod_sk),
            id(&plain_sk),
        ] {
            assert_eq!(
                deputy_badge_for_viewer(
                    &members,
                    &member_info,
                    &secrets,
                    owner_id,
                    viewer_id,
                    target
                ),
                sweep.get(&target).cloned(),
                "single-target lookup disagrees with the sweep for {target}"
            );
        }
    }

    /// An emoji nickname must not be able to paint an appointer name that
    /// looks like a second badge inside the tooltip.
    #[test]
    fn deputizer_names_are_sanitised() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let appointer_sk = SigningKey::generate(&mut rng);
        let deputy_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &appointer_sk.verifying_key()),
                authorized_member(&owner_sk, &deputy_sk.verifying_key()),
                member_invited_by(&appointer_sk, owner_id, &viewer_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Owner", vec![]),
                signed_member_info(&appointer_sk, "Eve 🛡👑", vec![id(&deputy_sk)]),
                signed_member_info(&deputy_sk, "Deputy", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        let badge = badges.get(&id(&deputy_sk)).expect("shield expected");
        assert_eq!(
            badge.deputized_by,
            vec![Appointer::Member("Eve".to_string(), id(&appointer_sk))]
        );
        assert!(!badge.tooltip().contains('🛡'));

        // The role labels are unquoted, so a nickname of `room owner` reads as
        // the nickname it is rather than as an owner appointment.
        let liar = deputy_badges_for_viewer(
            &members,
            &MemberInfoV1 {
                member_info: vec![
                    signed_member_info(&owner_sk, "Owner", vec![]),
                    signed_member_info(&appointer_sk, "room owner", vec![id(&deputy_sk)]),
                    signed_member_info(&deputy_sk, "Deputy", vec![]),
                    signed_member_info(&viewer_sk, "Viewer", vec![]),
                ],
            },
            &secrets,
            owner_id,
            id(&viewer_sk),
        );
        let badge = liar.get(&id(&deputy_sk)).expect("shield expected");
        assert_eq!(
            badge.deputized_by,
            vec![Appointer::Member(
                "room owner".to_string(),
                id(&appointer_sk)
            )],
            "a nickname of `room owner` must classify as a MEMBER, never as the \
             trusted `Appointer::Owner` label"
        );
        // And the tooltip, which is the flat surface a reader actually sees,
        // names no member at all.
        assert!(
            !badge.tooltip().contains("the room owner"),
            "a nickname of `room owner` forged an owner appointment in the \
             tooltip: {}",
            badge.tooltip()
        );
    }

    /// `build_deputizers_of` must order each deputy's appointers
    /// DETERMINISTICALLY (sorted by MemberId), not by `HashSet` iteration
    /// order. The row and the modal legend build this map independently, so a
    /// member appointed by multiple relevant deputizers would otherwise show
    /// "room owner, you" in one place and "you, room owner" in the other, or
    /// reorder between renders (freenet/river#451, Codex P3).
    #[test]
    fn build_deputizers_of_orders_appointers_deterministically() {
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, MemberInfoV1};

        let mut rng = rand::thread_rng();
        // A pool of appointers all deputizing the same target, built in a
        // shuffled input order; the output must be sorted regardless.
        let appointer_sks: Vec<SigningKey> =
            (0..6).map(|_| SigningKey::generate(&mut rng)).collect();
        let target_sk = SigningKey::generate(&mut rng);
        let target_id = MemberId::from(&target_sk.verifying_key());

        let mk_info = |sk: &SigningKey, deputies: Vec<MemberId>| {
            let mi = MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version: 0,
                preferred_nickname: river_core::room_state::privacy::SealedBytes::public(
                    b"n".to_vec(),
                ),
                deputies,
                kem_public_key: None,
            };
            AuthorizedMemberInfo::new_with_member_key(mi, sk)
        };

        let mut expected: Vec<MemberId> = appointer_sks
            .iter()
            .map(|sk| MemberId::from(&sk.verifying_key()))
            .collect();
        expected.sort_unstable();

        // Build the state twice with the appointer records in DIFFERENT input
        // orders; both must yield the same sorted appointer list for target.
        let build = |order: &[usize]| {
            let records: Vec<AuthorizedMemberInfo> = order
                .iter()
                .map(|&i| mk_info(&appointer_sks[i], vec![target_id]))
                .collect();
            let member_info = MemberInfoV1 {
                member_info: records,
            };
            build_deputizers_of(&member_info)
                .get(&target_id)
                .cloned()
                .unwrap_or_default()
        };

        assert_eq!(build(&[0, 1, 2, 3, 4, 5]), expected);
        assert_eq!(build(&[5, 3, 1, 4, 0, 2]), expected);
    }

    /// Production-code slice of this file (everything before the
    /// `#[cfg(test)]` test module). Used by the source-grep pins in this
    /// module so that prose / examples in the test module — which may
    /// legitimately *mention* the attribute name or attack pattern —
    /// can't either disarm or accidentally trip the assertions.
    ///
    /// Unlike [`prod_source`] this does NOT strip line comments, so a pin
    /// whose needle could survive as a commented-out call wants that one.
    fn production_source() -> &'static str {
        let source = include_str!("members.rs");
        let marker = "#[cfg(test)]";
        let cut = source
            .find(marker)
            .expect("members.rs should have a #[cfg(test)] block");
        &source[..cut]
    }

    /// Source-grep pin: NOTHING in `members.rs`'s production code may use
    /// the Dioxus unsafe attribute. The freenet/river#227 XSS came from
    /// routing the attacker-controlled `member.nickname` through that
    /// attribute. None of this file's components (member list, identity
    /// import/export) render markdown or any other source that needs it,
    /// so a blanket production-side ban is the strongest regression gate.
    ///
    /// The check tolerates whitespace before the `:` (`attr : "..."`,
    /// `attr  :`, etc.) so a rustfmt edge case can't silently disarm the
    /// pin. The attribute name itself isn't valid Rust as a bare
    /// identifier here, so a doc-comment mention is the only way it
    /// can appear in the production slice — and the assertion error
    /// message tells you to delete it or move it to test code.
    #[test]
    fn members_rs_production_does_not_use_dangerous_inner_html() {
        let prod = production_source();
        // Find any `dangerous_inner_html` occurrence and verify it is
        // NOT followed (after optional whitespace) by `:` — i.e. it is
        // not a Dioxus attribute use. A bare mention in a code comment
        // is OK (a future doc-comment in production code shouldn't
        // generally happen, but tolerating it avoids brittle failures).
        let mut search = prod;
        while let Some(idx) = search.find("dangerous_inner_html") {
            let after = &search[idx + "dangerous_inner_html".len()..];
            let after_ws = after.trim_start_matches([' ', '\t']);
            assert!(
                !after_ws.starts_with(':'),
                "members.rs production code must not use \
                 dangerous_inner_html: as a Dioxus attribute — \
                 member nicknames are attacker-controlled \
                 (freenet/river#227). Render as a Dioxus text node \
                 instead."
            );
            search = &after[1..];
        }
    }

    /// **SHOULD-FIX E — the warning must not be clippable.**
    ///
    /// `truncate` used to sit on the member-row BUTTON, which clipped the badge
    /// spans along with the name. Two consequences: a long nickname pushed the
    /// ⚠ and its `title`/`aria-label` out of view entirely, and because the
    /// sanitiser deliberately does NOT normalise `U+3000` IDEOGRAPHIC SPACE, a
    /// nickname like `"Ian Clarke" + "\u{3000}".repeat(13) + "."` rendered as
    /// `Ian Clarke…` — a visual clone whose warning was clipped off, well
    /// inside the nickname length limit.
    ///
    /// Source-scrape: this is a Dioxus tree with no headless harness here, and
    /// the property is a class on a specific element.
    #[test]
    fn the_warning_badge_cannot_be_clipped_by_a_long_nickname() {
        let src = include_str!("members.rs");
        // LINE-scoped, not byte-offset-scoped. The previous version sliced
        // `src[start..start + 2600]`, which lands on a char boundary today only
        // by luck: this file is full of multibyte glyphs (⚠ 🛡 👑 and the
        // homoglyph literals in the tests), and any edit that shifts one into
        // the cut panics the test with a slice error instead of a finding.
        let lines: Vec<&str> = src.lines().collect();
        let row_start = lines
            .iter()
            .position(|l| l.contains("\"data-testid\": \"member-item-"))
            .expect("the row");
        // The row, its avatar, name and badges, with their comments.
        let row_lines = &lines[row_start..(row_start + 60).min(lines.len())];

        let button_line = row_lines
            .iter()
            .skip_while(|l| !l.contains("button {"))
            .nth(1)
            .expect("the row button's class line");
        assert!(
            button_line.contains("class:"),
            "expected the class attribute on the line after `button {{`, got \
             {button_line:?}"
        );
        // `!contains("transition-colors truncate")` was strictly weaker than
        // the revert it blocks: `class: "truncate w-full ... transition-colors"`
        // reintroduces the bug and passes. The button carries no `truncate` at
        // all today, so assert exactly that.
        assert!(
            !button_line.contains("truncate"),
            "`truncate` must not sit on the row BUTTON in any position — it \
             clips the badge spans along with the name, so a long nickname \
             hides the warning: {button_line:?}"
        );
        // `min-w-0` is load-bearing for the same behaviour: without it the
        // flex item refuses to shrink below its content width, the row
        // overflows instead of truncating, and the badges go off the edge.
        assert!(
            button_line.contains("min-w-0"),
            "the row button must be `min-w-0` so the name can shrink instead \
             of pushing the badges out of the row: {button_line:?}"
        );

        let name_line = row_lines
            .iter()
            .find(|l| l.contains("\"{parts.nickname}\""))
            .expect("the nickname span exists");
        assert!(
            name_line.contains("truncate"),
            "the NAME span must be the thing that truncates: {name_line:?}"
        );
        assert!(
            name_line.contains("min-w-0"),
            "the name span must be `min-w-0`, or `truncate` has nothing to \
             shrink against and the badges are pushed out: {name_line:?}"
        );

        let tag_line = row_lines
            .iter()
            .find(|l| l.contains("member-icon"))
            .expect("the tag span exists");
        assert!(
            tag_line.contains("flex-shrink-0"),
            "every badge span must be `flex-shrink-0` so it can never be \
             clipped, whatever the nickname's length: {tag_line:?}"
        );
    }

    /// Source-grep pin: the member-row render MUST keep `parts.nickname`
    /// as a Dioxus text-node interpolation — `span { "{parts.nickname}" }`
    /// — not pass it through any string concatenation or attribute that
    /// evaluates HTML. Catches a future refactor that goes back to
    /// building an HTML string for the row (the freenet/river#227 shape).
    #[test]
    fn member_row_renders_nickname_as_text_node() {
        let prod = production_source();
        let needle = "\"{parts.nickname}\"";
        let at = prod
            .find(needle)
            .expect("MemberList must still render `parts.nickname`");
        // Check the interpolation's POSITION, not the whole element literally.
        // The literal form broke the moment the span gained a `class` — and it
        // would have passed unchanged for `dangerous_inner_html:
        // "{parts.nickname}"` had the element otherwise matched. In rsx a text
        // node follows `{` or `,`; an attribute value follows `:`.
        let preceding = prod[..at]
            .trim_end()
            .chars()
            .next_back()
            .expect("something precedes the interpolation");
        assert!(
            preceding == '{' || preceding == ',',
            "`parts.nickname` must be a Dioxus TEXT NODE (preceded by `{{` or \
             `,`), but it is preceded by {preceding:?} — an attribute-value \
             position. If that attribute is `dangerous_inner_html`, this \
             reopens freenet/river#227."
        );
        assert!(
            prod[at.saturating_sub(200)..at].contains("span {"),
            "`parts.nickname` is no longer rendered inside a `span`"
        );
    }

    /// Source-grep pin (freenet/river#414 REDESIGN): the overwrite path must
    /// swap the identity IN PLACE (keeping room_state) and must NOT resurrect the
    /// deleted empty-rebuild scaffolding. The behavioural swap logic is
    /// unit-tested on the pure helper; this pins that the deferred signal block
    /// actually routes overwrite → `swap_room_identity_in_place` and does not
    /// re-add `reset_room_for_resync` (which only existed to nurse the rebuilt
    /// empty room).
    #[test]
    fn complete_identity_import_overwrites_in_place_without_resync_reset() {
        let prod = production_source();
        assert!(
            prod.contains("swap_room_identity_in_place(existing, export)"),
            "complete_identity_import must swap the identity in place on overwrite \
             (keeping room_state), not rebuild empty (freenet/river#414 redesign)"
        );
        assert!(
            !prod.contains("reset_room_for_resync"),
            "the empty-rebuild scaffolding (reset_room_for_resync) must stay \
             deleted — the redesign keeps room_state, so there is nothing to nurse"
        );
    }

    /// Source-grep pin (freenet/river#414 REDESIGN, safety-critical): the import
    /// handler must gate the new-vs-overwrite decision on `rooms_load_is_authoritative`
    /// so it never decides on an unhydrated room set (which would build-empty over
    /// a real room). Both the render-time button gate and the handler safety-net
    /// must be present.
    #[test]
    fn handle_import_gates_on_hydration() {
        let prod = production_source();
        assert!(
            prod.contains("if !rooms_load_is_authoritative(load_state, saw_failure, recovery)"),
            "handle_import must refuse to decide on an incompletely-loaded or \
             mid-recovery room set (#414 redesign, Codex round-6 P1-1 + round-9 P1)"
        );
        // The button is enabled only for `ImportWait::Ready`, which
        // `import_wait` returns only for a hydrated room set (behaviour:
        // `import_wait_per_state`).
        assert!(
            prod.contains("disabled: wait != ImportWait::Ready"),
            "the Import button must be disabled until the room set is fully loaded (#414 redesign)"
        );
        let squeezed: String = prod.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            squeezed.contains("letwait=import_wait(rooms_hydrated,saw_fetch_failure,journal_gate,stall.stalled,load_idle,stall.past_ceiling,);"),
            "the dialog's state must derive from the hydration gate (#414 redesign)"
        );
    }

    /// Source-grep pin (freenet/river#414, Codex round-10 P2): a PARTIAL load
    /// failure (rail shows `List`, so its own Retry is hidden) must give the
    /// import modal a working way out — a "Retry loading rooms" control that
    /// re-fires the load — so imports aren't blocked indefinitely. Guarded on
    /// `saw_fetch_failure` so it only appears for a real failure.
    #[test]
    fn gated_import_offers_retry_on_partial_load_failure() {
        let prod = production_source();
        assert!(
            prod.contains("if saw_fetch_failure {"),
            "the gated import state must distinguish a partial-load FAILURE from \
             a still-loading state (freenet/river#414 round-10 P2)"
        );
        assert!(
            prod.contains("chat_delegate::retry_rooms_load();"),
            "the partial-load-failure state must wire a Retry button to \
             retry_rooms_load (freenet/river#414 round-10 P2)"
        );
        assert!(
            prod.contains("import-identity-retry-load"),
            "the Retry control needs a stable data-testid (import-identity-retry-load)"
        );
    }

    /// Source-grep pin (freenet/river#414, Codex round-6 P2-4): an in-place
    /// overwrite does NO GET, so `complete_identity_import` must itself trigger
    /// the new identity's member_info heal (via the shared
    /// `send_member_info_heal_update`) — otherwise the new identity renders
    /// "Unknown" to peers until an unrelated future heal. The heal must be built
    /// inside the ROOMS borrow (against the kept, secret-repopulated state).
    #[test]
    fn complete_identity_import_triggers_member_info_heal_on_overwrite() {
        let prod = production_source();
        assert!(
            prod.contains("existing.build_member_info_heal(&existing.room_state)"),
            "the overwrite must build the new identity's member_info heal against \
             the kept state (freenet/river#414 P2-4)"
        );
        assert!(
            prod.contains("send_member_info_heal_update("),
            "complete_identity_import must send the member_info heal UPDATE after an \
             in-place overwrite, since it does no GET (freenet/river#414 P2-4)"
        );
    }

    /// Source-grep pin (freenet/river#414 follow-up): a SUCCESSFUL identity
    /// import must auto-dismiss the modal (Ian hit the dialog staying open after
    /// importing). `complete_identity_import` is the single success path (every
    /// validation error returns in the caller before it), so the auto-close
    /// wiring lives there, guarded on the success flash so a manual close+reopen
    /// within the window can't clobber fresh state, and BOTH call sites hand it
    /// the `reset_and_close` closure. The error branches never call it, so an
    /// invalid token / still-loading state keeps the dialog open showing the error.
    #[test]
    fn successful_import_auto_dismisses_dialog() {
        let prod = production_source();

        // Stale pre-redesign copy is gone: the in-place swap keeps room_state, so
        // there is no re-fetch to wait on. Just confirm the import landed.
        assert!(
            !prod.contains("Syncing room state"),
            "the stale 'Syncing room state...' copy must be dropped; the in-place \
             swap keeps room_state (freenet/river#414 follow-up)"
        );
        assert!(
            prod.contains("Identity imported!"),
            "a successful import must show the 'Identity imported!' confirmation flash"
        );

        // The auto-close delays via the WASM-safe sleep, then runs inside defer().
        assert!(
            prod.contains("crate::util::sleep(crate::util::millis("),
            "the auto-dismiss must delay via the WASM-safe sleep before closing \
             (.claude/rules/dioxus-signal-safety.md)"
        );

        // Whitespace-normalized so rustfmt wrapping can't defeat the match.
        let normalized = prod.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            normalized
                .contains("if success_msg.try_read().is_ok_and(|m| m.is_some()) { close(); }"),
            "the auto-close must be GUARDED on the success flash still being shown, \
             so a manual close+reopen within the window can't clobber fresh state"
        );

        // Both success call sites (direct import + confirmed overwrite) pass the
        // modal-close closure to the success helper; the error branches never do.
        let call_sites = prod
            .matches("complete_identity_import(export, success_msg, error_msg, reset_and_close)")
            .count();
        assert_eq!(
            call_sites, 2,
            "both success call sites must pass reset_and_close so the dialog \
             auto-dismisses on success; found {call_sites}"
        );
    }

    /// Source-grep pin (freenet/river#414, Codex round 4): the token
    /// `oninput` must NOT clear `pending_import` synchronously — the component
    /// subscribes to that signal, so a synchronous clear can re-render mid-write
    /// and hit the Firefox-mobile `RefCell already borrowed` panic. The clear is
    /// wrapped in `crate::util::defer()`, guarded so a normal keystroke doesn't
    /// schedule one. Pin both: the guarded/deferred form is present, and the
    /// bare synchronous pair is gone.
    #[test]
    fn oninput_defers_pending_import_clear() {
        let prod = production_source();
        assert!(
            prod.contains("if pending_import.try_read().is_ok_and(|p| p.is_some()) {"),
            "the token oninput must guard + defer the pending_import clear"
        );
        // Whitespace-normalized so indentation/rustfmt changes can't defeat it.
        let normalized = prod.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            !normalized.contains("token_input.set(e.value()); pending_import.set(None);"),
            "the token oninput must not clear pending_import synchronously right \
             after setting the value (freenet/river#414) — defer the clear"
        );
    }

    /// Source-grep pin (freenet/river#414, Codex round 5): the UI overwrite path
    /// must prune the OLD identity's DM state when the imported key changes,
    /// symmetric to the CLI `--force` prune. Catches a refactor that drops the
    /// `prune_dm_state_for_room` wiring from the deferred signal block.
    #[test]
    fn complete_identity_import_prunes_dm_state_on_key_change() {
        // Whitespace-normalized so the multi-line call (owner_key + new_member_id)
        // is matched regardless of rustfmt wrapping.
        let prod = production_source()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            prod.contains("prune_dm_state_for_room( owner_key, new_member_id, )")
                || prod.contains("prune_dm_state_for_room(owner_key, new_member_id)"),
            "complete_identity_import must prune the old identity's DM state (keyed to \
             the NEW MemberId) on an overwrite that changes self_sk (freenet/river#414)"
        );
        // Gated on the key actually changing.
        assert!(
            prod.contains("if identity_changed {"),
            "the DM-state prune must be gated on the identity actually changing"
        );
    }

    /// Source-grep pin (freenet/river#420): the overwrite-confirm dialog must
    /// carry the multi-tab reversal warning telling the user to close other
    /// sessions for the room first (the documented limitation of the #414
    /// escape hatch).
    #[test]
    fn overwrite_confirm_dialog_warns_about_multitab_reversal() {
        let prod = production_source();
        assert!(
            prod.contains("import-identity-replace-multitab-warning"),
            "the confirm dialog must show the multi-tab reversal warning (#420)"
        );
        assert!(
            prod.contains("Close any other tabs or devices open to this room first"),
            "the multi-tab warning must tell the user to close other sessions first"
        );
    }

    #[test]
    fn legacy_invitation_without_room_secrets_decodes_to_empty() {
        // Backward-compat: an invitation encoded before `room_secrets`
        // existed must still decode, with the field defaulting to empty.
        #[derive(Serialize)]
        struct LegacyInvitation {
            room: VerifyingKey,
            invitee_signing_key: SigningKey,
            invitee: AuthorizedMember,
        }
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let invitee_sk = SigningKey::generate(&mut rng);
        let legacy = LegacyInvitation {
            room: owner_sk.verifying_key(),
            invitee_signing_key: invitee_sk.clone(),
            invitee: authorized_member(&owner_sk, &invitee_sk.verifying_key()),
        };
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&legacy, &mut bytes).unwrap();
        let encoded = bs58::encode(bytes).into_string();

        let decoded =
            Invitation::from_encoded_string(&encoded).expect("legacy invitation should decode");
        assert!(decoded.room_secrets.is_empty());
    }

    // ---------------------------------------------------------------
    // Impersonation warning (⚠) — wiring of `crate::util::confusable`
    // ---------------------------------------------------------------

    /// A room with `owner` (nickname `Room Owner`), a global moderator `mod`
    /// (nickname `Ian Clarke`, deputised by the owner), the `viewer`, and one
    /// extra member whose nickname the caller chooses.
    ///
    /// Returns the checker as the VIEWER sees it, plus the extra member's id —
    /// which is the shape every test below wants.
    fn impersonation_fixture(
        stranger_nickname: &str,
    ) -> (ImpersonationChecker, MemberId, MemberId, MemberId) {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let stranger_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &stranger_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                signed_member_info(&mod_sk, "Ian Clarke", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&stranger_sk, stranger_nickname, vec![]),
            ],
        };
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        // Precondition: the moderator really does carry a shield in this view.
        assert!(
            badges.contains_key(&id(&mod_sk)),
            "fixture precondition: the moderator must show a shield to the viewer"
        );

        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
        // **Precondition, and the one that matters for every "is NOT flagged"
        // test below.** A non-empty shield map does not imply a non-empty
        // PROTECTED set — `claimed_name` filters placeholder and generated
        // names, so the checker can come out empty while badges are populated.
        // Without this, `plainly_different_names_are_not_flagged` and
        // `legitimate_non_latin_names_are_not_flagged` would both pass against
        // a checker that can never flag anything.
        assert!(
            !checker.is_empty(),
            "fixture precondition: the protected set must be non-empty, or the \
             negative assertions below prove nothing"
        );
        (checker, owner_id, id(&mod_sk), id(&stranger_sk))
    }

    /// A room whose OWNER and DEPUTY both carry non-Latin names, so the
    /// cross-script folds are exercised against a non-Latin protected name —
    /// the direction that actually bites. Every other test protects a Latin
    /// name, where a Cyrillic candidate can only ever fold *toward* Latin.
    fn non_latin_fixture() -> (ImpersonationChecker, MemberId) {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let stranger_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &stranger_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                // Cyrillic owner, CJK deputy.
                signed_member_info(&owner_sk, "Дмитрий Волков", vec![id(&mod_sk)]),
                signed_member_info(&mod_sk, "李小龍", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&stranger_sk, "Stranger", vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        assert!(badges.contains_key(&id(&mod_sk)));
        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
        assert!(!checker.is_empty(), "non-Latin names must be protectable");
        (checker, id(&stranger_sk))
    }

    /// A protected name in a non-Latin script is still protected, and still does
    /// not swallow unrelated names in the same script.
    #[test]
    fn a_non_latin_protected_name_is_protected_without_over_matching() {
        let (checker, stranger) = non_latin_fixture();

        // A Latin-homoglyph attack on the Cyrillic owner: `Дмитрий` with a
        // Latin `T`-lookalike is not reachable, but the reverse IS — an
        // attacker who copies the name verbatim collides by construction.
        assert!(
            impersonation_warning_for_display(&checker, stranger, "Дмитрий Волков", None).is_some(),
            "a verbatim copy of the owner's Cyrillic name must be flagged"
        );
        assert!(
            impersonation_warning_for_display(&checker, stranger, "李小龍", None).is_some(),
            "a verbatim copy of the deputy's CJK name must be flagged"
        );

        // Other real names in the SAME scripts must not be caught.
        for name in [
            "Иван Петров",
            "Ольга Иванова",
            "Дмитрий Соколов", // shares a given name with the owner only
            "王小明",
            "李連杰",
            "さくら 田中",
            "Γιώργος Παπαδόπουλος",
        ] {
            assert_eq!(
                impersonation_warning_for_display(&checker, stranger, name, None),
                None,
                "{name:?} is an unrelated name in a protected script and must \
                 not be flagged"
            );
        }
    }

    /// **Regression: placeholder display names must never be protected.**
    ///
    /// `display_nickname` returns `"[Encrypted: {len} bytes, v{version}]"` when
    /// the unseal fails, which it does whenever the viewer's in-memory
    /// `secrets` map is missing the version — a real window, because `secrets`
    /// is `#[serde(skip)]` and rebuilt after every state ingestion.
    ///
    /// That string is a pure function of (nickname LENGTH, secret version), so
    /// it is shared by every member whose nickname is the same length. If it
    /// entered the protected set, one un-decryptable owner would flag a whole
    /// CLASS of innocent members at once, with no attacker present.
    #[test]
    fn undecryptable_and_placeholder_names_are_never_protected() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;
        use river_core::room_state::privacy::SealedBytes;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let a_sk = SigningKey::generate(&mut rng);
        let b_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);

        // A private room whose secret this viewer does not hold.
        let sealed =
            |len: usize, version: u32| SealedBytes::private(vec![7u8; len], [0u8; 12], version, 3);
        let signed_sealed = |sk: &SigningKey, nickname: SealedBytes| {
            use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
            AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: MemberId::from(&sk.verifying_key()),
                    version: 0,
                    preferred_nickname: nickname,
                    deputies: vec![],
                    kem_public_key: None,
                },
                sk,
            )
        };

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &a_sk.verifying_key()),
                authorized_member(&owner_sk, &b_sk.verifying_key()),
            ],
        };
        // The owner, the deputy and two ordinary members ALL have 12-byte
        // nicknames at v0, so all four render the identical placeholder.
        let member_info = MemberInfoV1 {
            member_info: vec![
                {
                    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
                    AuthorizedMemberInfo::new_with_member_key(
                        MemberInfo {
                            member_id: owner_id,
                            version: 0,
                            preferred_nickname: sealed(12, 0),
                            deputies: vec![id(&mod_sk)],
                            kem_public_key: None,
                        },
                        &owner_sk,
                    )
                },
                signed_sealed(&mod_sk, sealed(12, 0)),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_sealed(&a_sk, sealed(12, 0)),
                signed_sealed(&b_sk, sealed(12, 0)),
            ],
        };
        let no_secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        // Precondition: they really do all render the same placeholder string,
        // so a name-based protected set WOULD flag them all.
        let rendered = |sk: &SigningKey| {
            display_nickname(
                &member_info
                    .canonical(MemberId::from(&sk.verifying_key()))
                    .expect("record")
                    .member_info
                    .preferred_nickname,
                &no_secrets,
            )
        };
        assert_eq!(rendered(&a_sk), rendered(&mod_sk));
        assert_eq!(rendered(&a_sk), rendered(&b_sk));
        assert!(
            rendered(&a_sk).contains("Encrypted"),
            "precondition: the undecryptable placeholder is what renders, got {:?}",
            rendered(&a_sk)
        );

        let badges = deputy_badges_for_viewer(
            &members,
            &member_info,
            &no_secrets,
            owner_id,
            id(&viewer_sk),
        );
        assert!(
            badges.contains_key(&id(&mod_sk)),
            "precondition: the deputy still carries a shield"
        );
        let checker =
            impersonation_checker_for_viewer(&member_info, &no_secrets, owner_id, &badges);

        // Nothing is protected, so nobody is accused.
        assert!(
            checker.is_empty(),
            "no name in this room is a CLAIMED name, so the protected set must \
             be empty"
        );
        for sk in [&a_sk, &b_sk] {
            assert_eq!(
                impersonation_warning_for_display(&checker, id(sk), &rendered(sk), None),
                None,
                "an ordinary member must not be accused of impersonating an \
                 owner whose name merely failed to decrypt"
            );
        }
    }

    /// The `UNNAMED` placeholder is the same shape: a deputy whose nickname
    /// sanitises to nothing would otherwise flag every other member whose
    /// nickname also sanitises to nothing. `riverctl` writes `member_info`
    /// directly, so the nickname input's emoji rejection is not a boundary here.
    #[test]
    fn an_unnamed_deputy_is_not_protected() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let other_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &other_sk.verifying_key()),
            ],
        };
        // Emoji-only nicknames sanitise to `UNNAMED`.
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                signed_member_info(&mod_sk, "\u{1F6E1}\u{1F451}", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&other_sk, "\u{2B50}\u{1F3AA}", vec![]),
            ],
        };
        let unnamed = display_nickname(
            &member_info
                .canonical(id(&other_sk))
                .expect("record")
                .member_info
                .preferred_nickname,
            &secrets,
        );
        assert_eq!(
            unnamed,
            crate::util::display_name::UNNAMED,
            "precondition: an emoji-only nickname renders as the placeholder"
        );

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);

        assert_eq!(
            impersonation_warning_for_display(&checker, id(&other_sk), &unnamed, None),
            None,
            "`UNNAMED` is the placeholder for EVERY blank nickname, so it must \
             not be a protected name"
        );
        // The owner's real name is still protected, so this is not vacuous —
        // and it is protected AS THE OWNER. Mutating `ProtectedRole::Owner` to
        // `Deputy` in the builder survives every other test in this file, and
        // then the tooltip tells readers to hunt for a shield the owner does
        // not have.
        let owner_hit =
            impersonation_warning_for_display(&checker, id(&other_sk), "R00m 0wner", None)
                .expect("the owner's name must still be protected");
        assert_eq!(
            owner_hit.impersonated.role,
            ProtectedRole::Owner,
            "the owner's name must be protected as the OWNER — the tooltip's \
             remedy clause (a crown in the member list, not a shield) is \
             chosen from this role"
        );
        assert!(owner_hit.tooltip().contains("is NOT the room owner"));
    }

    /// A room where an ATTACKER (a strict ancestor of the viewer, so a
    /// viewer-relevant appointer) deputises a sockpuppet and names it whatever
    /// the caller asks. Returns the checker as the viewer sees it, plus the
    /// sockpuppet's id, an innocent bystander's id, and the real moderator's id.
    fn attacker_sockpuppet_fixture(
        puppet_nickname: &str,
    ) -> (ImpersonationChecker, MemberId, MemberId, MemberId) {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let attacker_sk = SigningKey::generate(&mut rng);
        let puppet_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let innocent_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        // The attacker invited the viewer, making the attacker a STRICT
        // ANCESTOR — which is all `viewer_relevant_deputizer_set` requires.
        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &attacker_sk.verifying_key()),
                authorized_member(&owner_sk, &puppet_sk.verifying_key()),
                authorized_member(&owner_sk, &innocent_sk.verifying_key()),
                member_invited_by(&attacker_sk, owner_id, &viewer_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                // The owner appoints the REAL moderator.
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                signed_member_info(&mod_sk, "Ian Clarke", vec![]),
                // The attacker appoints their sockpuppet. Nothing in
                // `MemberInfoV1::verify` stops this.
                signed_member_info(&attacker_sk, "Attacker", vec![id(&puppet_sk)]),
                signed_member_info(&puppet_sk, puppet_nickname, vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&innocent_sk, "Bob Smith", vec![]),
            ],
        };

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        // Precondition: the attack primitive works — the sockpuppet really does
        // carry a shield in the viewer's view. If this ever stops holding, the
        // tests below would pass for the wrong reason.
        assert!(
            badges.contains_key(&id(&puppet_sk)),
            "precondition: an ancestor's sockpuppet IS badged to the viewer, \
             which is exactly why the protected set must not follow the badge"
        );
        assert!(badges.contains_key(&id(&mod_sk)));

        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
        (checker, id(&puppet_sk), id(&innocent_sk), id(&mod_sk))
    }

    /// **The accepted cost of protecting every deputy, pinned so it stays
    /// deliberate.**
    ///
    /// The protected set IS attacker-writable: any strict ancestor of the viewer
    /// can deputise a sockpuppet and name it after an innocent member, and the
    /// innocent member then renders "this member is NOT a moderator" across the
    /// attacker's invite subtree, invisibly to the victim. `MemberInfoV1::verify`
    /// validates only the LENGTH of a `deputies` list, never who is in it, so
    /// nothing below the UI stops it.
    ///
    /// There was a gate here that admitted only owner- or viewer-appointed
    /// deputies. It closed this hole and, in the process, switched the feature
    /// off in the one room that has needed it: every deputy grant in the live
    /// Freenet Official room is issued by `Invite Bot`, not by the owner, so the
    /// gate protected the owner's name and nobody else's. The owner chose the
    /// wider set with this cost known.
    ///
    /// This test asserts the CURRENT behaviour rather than the desirable one. If
    /// it starts failing because someone re-narrowed the set, that is a policy
    /// change and needs the same sign-off — do not "fix" it by re-adding a gate.
    #[test]
    fn a_sockpuppet_can_inject_a_protected_name() {
        // The sockpuppet is named after the innocent member.
        let (checker, _puppet, innocent, _mod_id) = attacker_sockpuppet_fixture("Bob Smith");

        assert!(
            impersonation_warning_for_display(&checker, innocent, "Bob Smith", None).is_some(),
            "ACCEPTED COST: an ancestor's sockpuppet CAN aim the badge at an \
             innocent member. If this now returns None the protected set was \
             re-narrowed — see the doc comment before changing this assertion"
        );

        // And the room's REAL protected names still work, so this is not
        // vacuous: the owner-appointed moderator's name is still protected.
        assert!(
            impersonation_warning_for_display(&checker, innocent, "\u{0399}an Clarke", None)
                .is_some(),
            "the owner-appointed moderator's name must still be protected"
        );
    }

    /// **BLOCKING A2 — warning SUPPRESSION.** Being deputised must not buy
    /// immunity from impersonating someone else.
    ///
    /// The same primitive, aimed the other way: the sockpuppet names itself
    /// after the REAL moderator. Under a room-wide "privileged ⇒ never warned"
    /// exemption it rendered a genuine 🛡 and no ⚠ — and on the message author
    /// line that is worse than shipping nothing, because the real Ian is the
    /// OWNER and 👑 renders only in the member list, so the fake visually
    /// outranked the real one in the conversation.
    #[test]
    fn a_deputised_sockpuppet_cannot_suppress_its_own_warning() {
        let (checker, puppet, _innocent, mod_id) = attacker_sockpuppet_fixture("Ian Clarke");

        // The sockpuppet carries a GENUINE 🛡 in this viewer's view — that is
        // the whole primitive — so this is the case where a
        // "privileged ⇒ suppress" rule would hand it immunity. It must not.
        let warning = impersonation_warning_for_display(
            &checker,
            puppet,
            "Ian Clarke",
            Some(ProtectedRole::Deputy),
        )
        .expect("a sockpuppet wearing the moderator's name MUST be flagged");
        assert_eq!(warning.impersonated.display_name, "Ian Clarke");
        assert_eq!(warning.impersonated.role, ProtectedRole::Deputy);

        // Homoglyph variants too, not just the literal string.
        assert!(impersonation_warning_for_display(
            &checker,
            puppet,
            "\u{0399}an Clarke",
            Some(ProtectedRole::Deputy)
        )
        .is_some());

        // The REAL moderator is now flagged TOO, and that is the honest
        // outcome: the room genuinely contains two shielded members with the
        // same name, and the viewer genuinely cannot tell them apart. What must
        // NOT happen is the badge asserting something false about either of
        // them — neither is "NOT a moderator", because both hold a grant.
        let real = impersonation_warning_for_display(
            &checker,
            mod_id,
            "Ian Clarke",
            Some(ProtectedRole::Deputy),
        )
        .expect("the collision is symmetric: both shielded members are marked");
        for tip in [warning.tooltip(), real.tooltip()] {
            assert!(
                !tip.contains("is NOT"),
                "the tooltip asserts something false about a member who does \
                 hold a grant: {tip}"
            );
            assert!(tip.contains("Name conflict"), "{tip}");
            assert!(tip.contains("member ID"), "{tip}");
        }

        // The identity exemption is still keyed on the name's SOURCE, so the
        // real moderator is not accused of impersonating THEMSELVES: the
        // warning they get names the sockpuppet's entry, not their own.
        assert_ne!(real.impersonated.source, mod_id);
    }

    /// **Every deputy the viewer can see a shield for contributes a name**,
    /// whoever appointed them — owner, the viewer, or any other ancestor.
    ///
    /// The scope is deliberately the same set as the shield: a protected name is
    /// one whose authority this viewer would be fooled by, which is precisely
    /// the set whose 🛡 they can see. Narrowing it to owner-appointed grants
    /// protects nobody in the live Freenet Official room, where every grant
    /// comes from `Invite Bot`.
    #[test]
    fn every_badged_deputy_contributes_a_protected_name() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let mine_sk = SigningKey::generate(&mut rng);
        let ancestor_sk = SigningKey::generate(&mut rng);
        let theirs_sk = SigningKey::generate(&mut rng);
        let stranger_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &ancestor_sk.verifying_key()),
                authorized_member(&owner_sk, &theirs_sk.verifying_key()),
                authorized_member(&owner_sk, &stranger_sk.verifying_key()),
                member_invited_by(&ancestor_sk, owner_id, &viewer_sk.verifying_key()),
                member_invited_by(&viewer_sk, owner_id, &mine_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![]),
                // The viewer appoints `mine`; an unrelated ancestor appoints
                // `theirs`. Both are badged to the viewer.
                signed_member_info(&viewer_sk, "Viewer", vec![id(&mine_sk)]),
                signed_member_info(&ancestor_sk, "Ancestor", vec![id(&theirs_sk)]),
                signed_member_info(&mine_sk, "Trusted Mod", vec![]),
                signed_member_info(&theirs_sk, "Untrusted Mod", vec![]),
                signed_member_info(&stranger_sk, "Stranger", vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        assert!(
            badges.contains_key(&id(&mine_sk)) && badges.contains_key(&id(&theirs_sk)),
            "precondition: BOTH deputies are badged to this viewer"
        );

        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
        assert!(
            impersonation_warning_for_display(&checker, id(&stranger_sk), "Trusted Mod", None)
                .is_some(),
            "a deputy the VIEWER appointed is trusted, so their name is protected"
        );
        assert!(
            impersonation_warning_for_display(&checker, id(&stranger_sk), "Untrusted Mod", None)
                .is_some(),
            "a deputy appointed by ANOTHER ancestor is badged to this viewer, so \
             their name must be protected too — this is the case the live \
             Freenet Official room is entirely made of (every grant there comes \
             from `Invite Bot`, not the owner)"
        );
    }

    /// **Wiring pin for the ABSENCE of the appointer gate.**
    ///
    /// Source-scrape, because the gate this replaces was a single `continue`,
    /// and re-adding one is the obvious "fix" for
    /// `a_sockpuppet_can_inject_a_protected_name`. It is not a fix, it is a
    /// policy reversal: it switches the feature off for every real moderator in
    /// the Freenet Official room. Behavioural tests would not catch it either,
    /// because a fixture whose deputies happen to be owner-appointed passes
    /// under both policies.
    #[test]
    fn the_protected_set_is_not_gated_on_the_appointer() {
        let src = include_str!("members.rs");
        let start = src
            .find("pub(crate) fn impersonation_checker_for_viewer")
            .expect("the builder must exist");
        let end = src[start..]
            .find("\n/// The impersonation warning a surface actually RENDERS")
            .expect("the builder is followed by the render boundary")
            + start;
        // Comments in the body legitimately NAME the removed gate, so strip
        // them: the scrape must see code, not the explanation of why the code
        // is gone.
        let body: String = src[start..end]
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !body.contains("Appointer::"),
            "`impersonation_checker_for_viewer` gates the protected set on the \
             appointer again. That is a POLICY REVERSAL, not a bug fix — it \
             leaves every moderator in the Freenet Official room unprotected, \
             because every deputy grant there is issued by `Invite Bot` rather \
             than by the owner. See the doc on \
             `a_sockpuppet_can_inject_a_protected_name`."
        );
    }

    /// **The live Freenet Official topology, end to end.**
    ///
    /// This is the configuration the removed appointer gate broke, and the
    /// reason it was removed: in the real room every deputy grant is issued by
    /// `Invite Bot` (`PMAQEUP5`), not by the owner (`NRKA4WVX`) — verified
    /// 2026-07-25 with `riverctl debug room-state`. Under the gate the
    /// protected set was `{"Room Owner"}` and every actual moderator's name was
    /// unprotected, which is exactly the impersonation this feature exists to
    /// catch.
    ///
    /// Named after the real room on purpose: a fixture of anonymous `mod_a` /
    /// `mod_b` deputised by the owner passes under BOTH policies, which is why
    /// the gate survived review in the first place.
    #[test]
    fn the_live_freenet_official_topology_protects_every_moderator() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let bot_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let mods: Vec<(SigningKey, &str)> =
            ["Ian Clarke", "HostFat", "Ivvor", "ofansifkapital-xmpp"]
                .into_iter()
                .map(|name| (SigningKey::generate(&mut rng), name))
                .collect();

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        // The bot invited the viewer, so it is a strict ancestor and its grants
        // are viewer-relevant — the real room's shape.
        let mut members = vec![
            authorized_member(&owner_sk, &bot_sk.verifying_key()),
            member_invited_by(&bot_sk, owner_id, &viewer_sk.verifying_key()),
        ];
        let mut records = vec![
            // The owner deputizes NOBODY. Every grant comes from the bot.
            signed_member_info(&owner_sk, "Room Owner", vec![]),
            signed_member_info(
                &bot_sk,
                "Invite Bot",
                mods.iter().map(|(sk, _)| id(sk)).collect(),
            ),
            signed_member_info(&viewer_sk, "Viewer", vec![]),
        ];
        for (sk, name) in &mods {
            members.push(member_invited_by(&bot_sk, owner_id, &sk.verifying_key()));
            records.push(signed_member_info(sk, name, vec![]));
        }
        let members = MembersV1 { members };
        let member_info = MemberInfoV1 {
            member_info: records,
        };

        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        for (sk, name) in &mods {
            assert!(
                badges.contains_key(&id(sk)),
                "precondition: {name} carries a shield in the viewer's view"
            );
        }
        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);

        // An impostor joins under a homoglyph of each moderator's name and of
        // the owner's. Every one must be flagged.
        let impostor = MemberId::from(&SigningKey::generate(&mut rng).verifying_key());
        for spoof in [
            "\u{0399}an Clarke",          // Greek capital iota — the live attack
            "lan Clarke",                 // lowercase L
            "IAN CLARKE",                 // case
            "Ian Clarke",                 // exact
            "H0stFat",                    // zero for O
            "lvvor",                      // lowercase L for capital I
            "IVVOR",                      // case, through the second fold
            "\u{2C9E}fansifkapital-xmpp", // Coptic O
            "R00m 0wner",
        ] {
            assert!(
                impersonation_warning_for_display(&checker, impostor, spoof, None).is_some(),
                "an impostor wearing {spoof:?} must be flagged — this is the \
                 exact room the feature was built for"
            );
        }

        // ...and every genuine moderator, under their own name, is untouched.
        for (sk, name) in &mods {
            assert_eq!(
                impersonation_warning_for_display(
                    &checker,
                    id(sk),
                    name,
                    Some(ProtectedRole::Deputy)
                ),
                None,
                "the real {name} must never be badged for their own name"
            );
        }
        assert_eq!(
            impersonation_warning_for_display(
                &checker,
                owner_id,
                "Room Owner",
                Some(ProtectedRole::Owner)
            ),
            None
        );
    }

    /// **P3.5 — the guards must be as wide as the matcher they gate.**
    ///
    /// `is_generated_handle` is exact-string; the matcher compares folds. So a
    /// moderator who merely styles their own name in lower case used to inject
    /// a protected name that tier-1 matches the handle River assigned to
    /// somebody else — putting "this member is NOT a moderator" on a member who
    /// never typed anything. No attacker required.
    #[test]
    fn a_confusable_variant_of_a_generated_handle_is_not_protected() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        // Every one of these is `!= "Amber Worm"`, so the old exact filter let
        // it through, and every one is a tier-1 match for `Amber Worm`.
        for styled in [
            "amber worm",
            "AMBER WORM",
            "AmberWorm",
            "Amber\u{3000}Worm",
            "Arnber Worm",
            "Amber W0rm",
            "Amber Worrn",
        ] {
            assert!(
                !crate::nickname::is_generated_handle(styled),
                "precondition: `{styled}` is NOT an exact generated handle, \
                 which is why the exact filter passed it"
            );

            let mut rng = rand::thread_rng();
            let owner_sk = SigningKey::generate(&mut rng);
            let mod_sk = SigningKey::generate(&mut rng);
            let holder_sk = SigningKey::generate(&mut rng);

            let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
            let owner_id = id(&owner_sk);
            let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

            let members = MembersV1 {
                members: vec![
                    authorized_member(&owner_sk, &mod_sk.verifying_key()),
                    authorized_member(&owner_sk, &holder_sk.verifying_key()),
                ],
            };
            let member_info = MemberInfoV1 {
                member_info: vec![
                    signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                    signed_member_info(&mod_sk, styled, vec![]),
                    signed_member_info(&holder_sk, "Amber Worm", vec![]),
                ],
            };
            let badges = deputy_badges_for_viewer(
                &members,
                &member_info,
                &secrets,
                owner_id,
                id(&holder_sk),
            );
            assert!(
                badges.contains_key(&id(&mod_sk)),
                "precondition: the styled moderator is badged"
            );

            let checker =
                impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
            assert_eq!(
                impersonation_warning_for_display(&checker, id(&holder_sk), "Amber Worm", None),
                None,
                "the member River ASSIGNED `Amber Worm` was accused because a \
                 moderator styled their own name `{styled}` — the handle filter \
                 must compare skeletons, not strings"
            );
        }
    }

    /// **P3.6 — `"Unknown"` is the no-record fallback and must be filtered.**
    ///
    /// A deputy whose `member_info` record literally SAYS `Unknown` (or any
    /// fold of it) would flag every member whose record has not synced yet —
    /// simultaneously, with no attacker, during an ordinary sync gap. The
    /// existing `a_privileged_member_without_member_info_is_not_protected` covers a deputy
    /// with NO record; this covers one whose record carries the placeholder.
    #[test]
    fn an_unknown_named_deputy_is_not_protected() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        for spelled in ["Unknown", "unknown", "UNKNOWN", "Unkn0wn", "Unknovvn"] {
            let mut rng = rand::thread_rng();
            let owner_sk = SigningKey::generate(&mut rng);
            let mod_sk = SigningKey::generate(&mut rng);
            let viewer_sk = SigningKey::generate(&mut rng);
            let nameless_sk = SigningKey::generate(&mut rng);

            let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
            let owner_id = id(&owner_sk);
            let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

            let members = MembersV1 {
                members: vec![
                    authorized_member(&owner_sk, &mod_sk.verifying_key()),
                    authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                    authorized_member(&owner_sk, &nameless_sk.verifying_key()),
                ],
            };
            // `nameless` deliberately has NO member_info record, so both render
            // surfaces fall back to `UNKNOWN_MEMBER` for them.
            let member_info = MemberInfoV1 {
                member_info: vec![
                    signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                    signed_member_info(&mod_sk, spelled, vec![]),
                    signed_member_info(&viewer_sk, "Viewer", vec![]),
                ],
            };
            let badges = deputy_badges_for_viewer(
                &members,
                &member_info,
                &secrets,
                owner_id,
                id(&viewer_sk),
            );
            assert!(badges.contains_key(&id(&mod_sk)), "precondition: badged");

            let checker =
                impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
            assert_eq!(
                impersonation_warning_for_display(
                    &checker,
                    id(&nameless_sk),
                    crate::util::display_name::UNKNOWN_MEMBER,
                    None,
                ),
                None,
                "a deputy whose record says `{spelled}` accused every member \
                 waiting for their member_info to sync"
            );
        }
    }

    /// **The motivating attack.** `Ιan Clarke` with a Greek capital iota
    /// (U+0399) renders identically to the moderator's `Ian Clarke` and walks
    /// past every character-blocking rule River has: U+0399 is a letter, and
    /// rejecting it would break real Greek names.
    #[test]
    fn a_greek_homoglyph_of_a_deputys_name_is_flagged() {
        let homoglyph = "\u{0399}an Clarke";
        assert_ne!(homoglyph, "Ian Clarke", "precondition: different bytes");
        assert!(
            !crate::util::display_name::contains_hidden_chars(homoglyph),
            "precondition: the existing invisible-character defence does NOT \
             catch this, which is why the confusable check exists"
        );

        let (checker, _owner, mod_id, stranger) = impersonation_fixture(homoglyph);
        let warning = impersonation_warning_for_display(&checker, stranger, homoglyph, None)
            .expect("a Greek-iota homoglyph of a moderator's name must be flagged");

        assert_eq!(warning.tier, ConfusableTier::Identical);
        assert_eq!(warning.impersonated.role, ProtectedRole::Deputy);
        assert_eq!(warning.impersonated.display_name, "Ian Clarke");
        // The identified victim is on the WARNING, for a surface that can render
        // it as its own DOM node. It is deliberately NOT in the flat tooltip —
        // see `ImpersonationWarning::tooltip`, which names the role instead.
        assert!(
            !warning.tooltip().contains("Ian Clarke"),
            "no nickname may reach the flat tooltip: {}",
            warning.tooltip()
        );
        assert!(warning.tooltip().contains("is NOT a moderator"));

        // ...and the real moderator, under the real name, is untouched.
        assert_eq!(
            impersonation_warning_for_display(&checker, mod_id, "Ian Clarke", None),
            None
        );
    }

    /// Requirement one: identity beats name. The genuine article is resolved by
    /// `MemberId`, which is derived from a keypair and cannot be chosen, so no
    /// nickname can make a real moderator or the owner look like an impostor.
    #[test]
    fn the_genuine_owner_and_deputy_are_never_flagged() {
        let (checker, owner_id, mod_id, stranger) = impersonation_fixture("Bystander");

        // Each under their own name.
        assert_eq!(
            impersonation_warning_for_display(&checker, mod_id, "Ian Clarke", None),
            None,
            "the real moderator must never be flagged for their own name"
        );
        assert_eq!(
            impersonation_warning_for_display(&checker, owner_id, "Room Owner", None),
            None,
            "the owner must never be flagged for their own name"
        );

        // Including under FOLDED variants of their own name — the exemption is
        // per-identity, not per-literal-string.
        for name in ["\u{0399}an Clarke", "lan Clarke", "IAN CLARKE"] {
            assert_eq!(
                impersonation_warning_for_display(&checker, mod_id, name, None),
                None,
                "the real moderator was flagged for a variant of their OWN name: {name:?}"
            );
        }
        assert_eq!(
            impersonation_warning_for_display(&checker, owner_id, "R00m 0wner", None),
            None
        );

        // **The invariant is narrow, and deliberately so.** Taking a name that
        // is NOT yours is flagged even when you hold privilege: the exemption
        // is keyed on the member a protected name was TAKEN FROM, not on a
        // room-wide "privileged" set. The broad version was attacker-extendable
        // — a strict ancestor of the viewer can deputise a sockpuppet, which
        // put the sockpuppet in that set and let it wear `"Ian Clarke"` with a
        // genuine shield and no warning.
        assert!(
            impersonation_warning_for_display(&checker, owner_id, "Ian Clarke", None).is_some(),
            "the owner renaming themselves after a moderator IS impersonating \
             that moderator, and must be flagged"
        );

        // The exemption is identity-scoped, not name-scoped: the SAME names on
        // an unprivileged member are flagged. Without this half the test above
        // would pass against a checker that never flags anything.
        assert!(
            impersonation_warning_for_display(&checker, stranger, "\u{0399}an Clarke", None)
                .is_some(),
            "an unprivileged member using the moderator's name must be flagged"
        );
        assert!(
            impersonation_warning_for_display(&checker, stranger, "R00m 0wner", None).is_some(),
            "an unprivileged member using the owner's name must be flagged"
        );
    }

    /// The other half of the bargain: ordinary members must not be accused.
    #[test]
    fn plainly_different_names_are_not_flagged() {
        let (checker, _owner, _mod, stranger) = impersonation_fixture("Bystander");
        for name in [
            "Bystander",
            "Alice",
            "HostFat",
            "Clark Kent",
            "Linus Clarke",
            "Ian Clarke's Dad",
            "zorolin",
            "Bob Smith",
        ] {
            assert_eq!(
                impersonation_warning_for_display(&checker, stranger, name, None),
                None,
                "{name:?} is an ordinary name and must not be accused"
            );
        }
    }

    /// A confusable check that flags real people's names is worse than the
    /// problem it solves — and it would land hardest on the users least able to
    /// argue with it. Same guard `display_name::real_names_in_other_scripts_are_untouched`
    /// provides for sanitisation, applied to the rendered warning.
    #[test]
    fn legitimate_non_latin_names_are_not_flagged() {
        let (checker, _owner, _mod, stranger) = impersonation_fixture("Bystander");
        for name in [
            "Иван Петров",          // Russian
            "Ольга Иванова",        // Russian
            "Γιώργος Παπαδόπουλος", // Greek
            "Νίκος Παπαδόπουλος",   // Greek
            "さくら 田中",          // Japanese
            "山田\u{3000}太郎",     // Japanese, ideographic space
            "李小龍",               // Chinese
            "김민준",               // Korean
            "محمد عبد الله",        // Arabic
            "علی\u{200C}رضا",       // Persian, ZWNJ as orthography
            "דָּוִד",                  // Hebrew with niqqud
            "अमिताभ बच्चन",          // Devanagari
            "Nguyễn Thị Hương",     // Vietnamese
            "François Müller",      // accented Latin
        ] {
            assert_eq!(
                impersonation_warning_for_display(&checker, stranger, name, None),
                None,
                "a legitimate name was accused of impersonation: {name:?}"
            );
        }
    }

    /// **The tier decision.** The engine reports near-misses; this UI does not
    /// render them. Asserting the engine still FINDS the near-miss is the point
    /// — otherwise this passes for the wrong reason (an engine that stopped
    /// detecting it) and the tier rule would be untested.
    #[test]
    fn near_miss_is_never_rendered() {
        let (checker, _owner, _mod, stranger) = impersonation_fixture("Bystander");

        for (name, why) in [
            ("Ian Clark", "one character short"),
            ("Ian Clrake", "transposition"),
            ("Ian Clarkee", "one character long"),
        ] {
            // The engine finds it...
            let raw = checker
                .check(stranger, name)
                .unwrap_or_else(|| panic!("engine should still detect {name:?} ({why})"));
            assert_eq!(
                raw.tier,
                ConfusableTier::NearMiss,
                "{name:?} should be a near-miss, not an identical skeleton"
            );
            // ...and the render boundary drops it.
            assert_eq!(
                impersonation_warning_for_display(&checker, stranger, name, None),
                None,
                "{name:?} ({why}) is a near-miss and must not render a badge"
            );
        }
    }

    /// The protected set is DERIVED from room state, so it tracks a deputize and
    /// a revoke with no hand-maintained list anywhere.
    #[test]
    fn the_protected_set_follows_deputize_and_revoke() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let impostor_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &impostor_sk.verifying_key()),
            ],
        };

        // The one thing that varies between the two states: whether the owner's
        // signed `deputies` list names the moderator.
        let build = |deputies: Vec<MemberId>| {
            let member_info = MemberInfoV1 {
                member_info: vec![
                    signed_member_info(&owner_sk, "Room Owner", deputies),
                    signed_member_info(&mod_sk, "Ian Clarke", vec![]),
                    signed_member_info(&viewer_sk, "Viewer", vec![]),
                    signed_member_info(&impostor_sk, "\u{0399}an Clarke", vec![]),
                ],
            };
            let badges = deputy_badges_for_viewer(
                &members,
                &member_info,
                &secrets,
                owner_id,
                id(&viewer_sk),
            );
            impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges)
        };

        // Deputised: the moderator's name is protected, so the homoglyph warns.
        let deputised = build(vec![id(&mod_sk)]);
        assert!(
            impersonation_warning_for_display(
                &deputised,
                id(&impostor_sk),
                "\u{0399}an Clarke",
                None
            )
            .is_some(),
            "while the moderator is deputised their name must be protected"
        );

        // Revoked: the same room, the same nicknames, the same impostor — and
        // no warning, because `Ian Clarke` is now an ordinary member's name.
        let revoked = build(vec![]);
        assert_eq!(
            impersonation_warning_for_display(
                &revoked,
                id(&impostor_sk),
                "\u{0399}an Clarke",
                None
            ),
            None,
            "after the deputy grant is revoked the name is no longer protected"
        );

        // The owner is protected in BOTH states — the owner's protection comes
        // from being the owner, not from any deputy grant.
        for (label, checker) in [("deputised", &deputised), ("revoked", &revoked)] {
            assert!(
                impersonation_warning_for_display(checker, id(&impostor_sk), "R00m 0wner", None)
                    .is_some(),
                "the owner must stay protected in the {label} state"
            );
        }
    }

    /// A member who never typed a nickname wears a handle River derived from
    /// their key. Two members can be assigned the same one — with ~120 members
    /// in a room, more likely than not — and that collision is River's doing,
    /// not an imitation either of them performed. Protecting an unclaimed name
    /// would turn it into an accusation.
    #[test]
    fn a_deputys_generated_handle_is_not_protected() {
        // A real assignable handle, so this cannot pass because the string
        // happens not to match.
        let handle = format!(
            "{} {}",
            crate::nickname::FIRST_NAMES[0],
            crate::nickname::LAST_NAMES[0]
        );
        assert!(
            crate::nickname::is_generated_handle(&handle),
            "precondition: {handle:?} must be a handle River can assign"
        );

        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let twin_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &twin_sk.verifying_key()),
            ],
        };
        // The moderator never chose a nickname; an unrelated member drew the
        // same handle.
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                signed_member_info(&mod_sk, &handle, vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&twin_sk, &handle, vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        assert!(
            badges.contains_key(&id(&mod_sk)),
            "precondition: the moderator still carries a shield"
        );

        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
        assert_eq!(
            impersonation_warning_for_display(&checker, id(&twin_sk), &handle, None),
            None,
            "an assigned handle is not a claimed identity; colliding with one \
             must not put an impersonation badge on a member who did nothing"
        );

        // But the identity exemption is still wider than the protected set: the
        // owner's CHOSEN name stays protected in the same room, so this test
        // cannot pass by producing an empty checker.
        assert!(
            impersonation_warning_for_display(&checker, id(&twin_sk), "R00m 0wner", None).is_some(),
            "the owner's chosen name must still be protected"
        );
    }

    /// A member with no `member_info` record renders as `"Unknown"`, and so does
    /// every other member without one. Protecting that string would flag all of
    /// them for impersonating each other.
    #[test]
    fn a_privileged_member_without_member_info_is_not_protected() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let nameless_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &nameless_sk.verifying_key()),
            ],
        };
        // The moderator is deputised but has NO member_info record at all.
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);

        // `"Unknown"` is what the member list renders for a member with no
        // record; it must not be a protected name.
        assert_eq!(
            impersonation_warning_for_display(&checker, id(&nameless_sk), "Unknown", None),
            None,
            "`Unknown` is the placeholder for EVERY record-less member, so \
             protecting it would accuse all of them"
        );
        // The owner's real name is still protected.
        assert!(
            impersonation_warning_for_display(&checker, id(&nameless_sk), "R00m 0wner", None)
                .is_some()
        );
    }

    /// A shielded deputy with a name of their own shows no ⚠, and two
    /// owner-appointed deputies whose names COLLIDE both do.
    ///
    /// **This used to claim the two badges are mutually exclusive, which is no
    /// longer true and should not be restored.** That held only because a
    /// privileged member was exempt from every protected name — the broad rule
    /// an attacker extended by deputising a sockpuppet. With the exemption
    /// keyed per-name, two genuine deputies with confusable names warn about
    /// each other, which is the honest answer: the owner appointed two people a
    /// reader cannot tell apart, and surfacing that is the feature working.
    #[test]
    fn a_deputy_shows_no_warning_unless_a_protected_name_collides() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_a_sk = SigningKey::generate(&mut rng);
        let mod_b_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_a_sk.verifying_key()),
                authorized_member(&owner_sk, &mod_b_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
            ],
        };
        // Case 1: two owner-appointed deputies with DISTINCT names. Neither
        // shows a warning — the common case, and the one that matters for not
        // badging the people the shield is meant to vouch for.
        let distinct = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_a_sk), id(&mod_b_sk)]),
                signed_member_info(&mod_a_sk, "Ian Clarke", vec![]),
                signed_member_info(&mod_b_sk, "Nacho Duart", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &distinct, &secrets, owner_id, id(&viewer_sk));
        let checker = impersonation_checker_for_viewer(&distinct, &secrets, owner_id, &badges);
        for (sk, name) in [(&mod_a_sk, "Ian Clarke"), (&mod_b_sk, "Nacho Duart")] {
            assert!(
                badges.contains_key(&id(sk)),
                "precondition: {name:?} carries a shield"
            );
            assert_eq!(
                impersonation_warning_for_display(&checker, id(sk), name, None),
                None,
                "a shielded deputy with a name of their own must show no warning"
            );
        }

        // Case 2: two owner-appointed deputies whose names COLLIDE. Both are
        // flagged, each naming the other — the exemption covers only your own
        // identity.
        let colliding = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_a_sk), id(&mod_b_sk)]),
                signed_member_info(&mod_a_sk, "Ian Clarke", vec![]),
                signed_member_info(&mod_b_sk, "\u{0399}an Clarke", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &colliding, &secrets, owner_id, id(&viewer_sk));
        let checker = impersonation_checker_for_viewer(&colliding, &secrets, owner_id, &badges);
        for (sk, name) in [(&mod_a_sk, "Ian Clarke"), (&mod_b_sk, "\u{0399}an Clarke")] {
            assert!(
                impersonation_warning_for_display(&checker, id(sk), name, None).is_some(),
                "two deputies a reader cannot tell apart must BOTH be flagged; \
                 exempting them is the broad rule an attacker extended"
            );
        }
    }

    /// **A shield and a warning CAN both render**, and the tooltip must not
    /// then assert something false.
    ///
    /// Three comments in this codebase used to claim the two badges were
    /// mutually exclusive, citing a pin test that was never written; one of
    /// them went on to describe the pair as "a single badge position in
    /// practice", which invites a refactor that collapses the slots. Case 2 of
    /// `a_deputy_shows_no_warning_unless_a_protected_name_collides` disproves
    /// the claim, so this is the pin the comments should always have had.
    #[test]
    fn a_shield_and_a_warning_can_both_render() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_a_sk = SigningKey::generate(&mut rng);
        let mod_b_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_a_sk.verifying_key()),
                authorized_member(&owner_sk, &mod_b_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
            ],
        };
        // Two deputies a reader cannot tell apart, plus an OWNER whose name
        // collides with them — the second reachable case, and the one where the
        // old tooltip told the room owner they were not a moderator.
        let colliding = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "lan Clarke", vec![id(&mod_a_sk), id(&mod_b_sk)]),
                signed_member_info(&mod_a_sk, "Ian Clarke", vec![]),
                signed_member_info(&mod_b_sk, "\u{0399}an Clarke", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &colliding, &secrets, owner_id, id(&viewer_sk));
        let checker = impersonation_checker_for_viewer(&colliding, &secrets, owner_id, &badges);

        for (member, name) in [
            (id(&mod_a_sk), "Ian Clarke"),
            (id(&mod_b_sk), "\u{0399}an Clarke"),
            (owner_id, "lan Clarke"),
        ] {
            let privilege = privilege_in_view(member, owner_id, &badges);
            assert!(
                privilege.is_some(),
                "precondition: {name:?} holds privilege, so a badge renders"
            );
            let warning = impersonation_warning_for_display(&checker, member, name, privilege)
                .unwrap_or_else(|| {
                    panic!(
                        "{name:?} shares a skeleton with another protected name, so it is flagged"
                    )
                });
            assert_eq!(warning.flagged_privilege, privilege);

            // The badge is NOT suppressed — suppression is the immunity a
            // deputised sockpuppet wants — but the sentence is true of a
            // member who does hold a grant.
            let tip = warning.tooltip();
            assert!(
                !tip.contains("is NOT"),
                "a privileged member was told they are not privileged: {tip}"
            );
            assert!(tip.contains("Name conflict"), "{tip}");
        }

        // ...and an ordinary member colliding with the same names still gets
        // the accusing wording, so the rewrite is scoped, not blanket.
        let stranger = MemberId::from(&SigningKey::generate(&mut rng).verifying_key());
        let tip = impersonation_warning_for_display(&checker, stranger, "Ian Clarke", None)
            .expect("an unprivileged impostor is still flagged")
            .tooltip();
        assert!(tip.contains("is NOT"), "{tip}");
    }

    /// The protected set is built from a `HashMap`, so its iteration order is
    /// per-process random. Two protected members CAN share a skeleton (a
    /// sockpuppet deputised under a real moderator's name), and without the sort
    /// in `impersonation_checker_for_viewer` the tooltip would name a different
    /// victim between renders of the same room.
    #[test]
    fn the_named_victim_is_stable_across_rebuilds() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_a_sk = SigningKey::generate(&mut rng);
        let mod_b_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let impostor_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_a_sk.verifying_key()),
                authorized_member(&owner_sk, &mod_b_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &impostor_sk.verifying_key()),
            ],
        };
        // Two deputies whose names fold to the SAME skeleton.
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_a_sk), id(&mod_b_sk)]),
                signed_member_info(&mod_a_sk, "Ian Clarke", vec![]),
                signed_member_info(&mod_b_sk, "lan Clarke", vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&impostor_sk, "1an Clarke", vec![]),
            ],
        };

        let named = || {
            let badges = deputy_badges_for_viewer(
                &members,
                &member_info,
                &secrets,
                owner_id,
                id(&viewer_sk),
            );
            let checker =
                impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);
            impersonation_warning_for_display(&checker, id(&impostor_sk), "1an Clarke", None)
                .expect("the impostor is flagged")
                .impersonated
                .display_name
        };

        let first = named();
        for _ in 0..24 {
            assert_eq!(
                named(),
                first,
                "the tooltip named a different victim on a rebuild of the same \
                 room state; the protected set is not deterministically ordered"
            );
        }
    }

    /// The member row renders the warning as its own tag, FIRST, carrying the
    /// unforgeable glyph and the full tooltip.
    #[test]
    fn the_member_row_renders_the_warning_first() {
        let mut display = make_member_display("\u{0399}an Clarke");
        // A member wearing several relationship tags, so "first" is a real
        // assertion rather than the only possibility.
        display.is_self = true;
        display.invited_by_you = true;
        display.impersonation = Some(ImpersonationWarning {
            impersonated: ProtectedName::new(
                ProtectedRole::Deputy,
                "Ian Clarke",
                MemberId(freenet_scaffold::util::FastHash(1)),
            ),
            tier: ConfusableTier::Identical,
            flagged_privilege: None,
        });

        let parts = member_display_parts(&display);
        let first = parts.tags.first().expect("at least one tag");
        let (glyph, tooltip) = (&first.glyph, &first.tooltip);
        assert_eq!(
            *glyph,
            crate::util::confusable::WARNING_GLYPH,
            "the impersonation warning must be the FIRST tag, next to the name; \
             tags were {:?}",
            parts.tags.iter().map(|t| t.glyph).collect::<Vec<_>>()
        );
        assert!(tooltip.contains("is NOT a moderator"), "{tooltip}");
        // The row's tooltip is flat hover text, so it must carry no nickname —
        // the member row is one of the surfaces that cannot render separate
        // nodes for it.
        assert!(!tooltip.contains("Ian Clarke"), "{tooltip}");
        // The relationship tags are still rendered, after it.
        assert!(parts.tags.len() > 1);

        // And no warning ⇒ no tag.
        display.impersonation = None;
        assert!(!member_display_parts(&display)
            .tags
            .iter()
            .any(|t| t.glyph == crate::util::confusable::WARNING_GLYPH));
    }

    /// **The residual #488 knowingly left open, and this warning is its only
    /// mitigation.**
    ///
    /// An Ideographic Variation Selector is legitimate orthography — `辻` has
    /// the registered variant `辻\u{E0100}` — so #488 deliberately KEEPS one
    /// after an ideograph rather than stripping it. The cost is that
    /// `"李\u{E0100}小龍"` and `"李小龍"` render identically on any font without
    /// an IVD entry for the sequence, which is a clone of another member's
    /// rendered name that `sanitize_display_name` will not remove.
    ///
    /// The layering is what closes it. `is_display_hidden` keeps the selectors
    /// INSIDE its plane-14 range and the in-context exception is applied ON TOP
    /// by `sanitize_display_name` / `contains_hidden_chars`, so
    /// `confusable::skeleton` — which calls `is_display_hidden` DIRECTLY — still
    /// folds the two names together and this warning fires.
    ///
    /// That makes the dependency mutual and easy to break from either side:
    /// moving the carve-out INTO `is_display_hidden` (punching a hole in the
    /// range instead of layering over it) would silently switch this warning
    /// off and leave the residual undetectable. #488 documents that at the call
    /// site; this test is the CI gate on our side of it.
    #[test]
    fn an_ideographic_variation_selector_clone_is_flagged() {
        use river_core::room_state::member::MembersV1;
        use river_core::room_state::member_info::MemberInfoV1;

        const IVS: char = '\u{E0100}';
        let real = "李小龍";
        let clone = format!("李{IVS}小龍");

        // Preconditions, and the reason this test has to exist.
        //
        // 1. The IVS SURVIVES sanitisation, so the two members really do render
        //    a pixel-identical name — the existing invisible-character defence
        //    does not catch this one, by design.
        assert_eq!(
            crate::util::display_name::sanitize_display_name(&clone),
            clone,
            "#488 keeps an IVS after an ideograph; if that changed, this \
             residual is closed elsewhere and this test should be revisited"
        );
        assert!(
            !crate::util::display_name::contains_hidden_chars(&clone),
            "the nickname input accepts it too — the residual is real"
        );
        assert_ne!(clone, real, "different strings, identical rendering");

        // 2. But `skeleton` folds them together, because it consults
        //    `is_display_hidden` directly and the selectors are still inside
        //    its plane-14 range.
        assert_eq!(
            crate::util::confusable::skeleton(&clone),
            crate::util::confusable::skeleton(real),
            "the confusable fold must see through an IVS, or the warning \
             cannot fire on this residual"
        );

        // End to end, through the real protected-set derivation.
        let mut rng = rand::thread_rng();
        let owner_sk = SigningKey::generate(&mut rng);
        let mod_sk = SigningKey::generate(&mut rng);
        let viewer_sk = SigningKey::generate(&mut rng);
        let impostor_sk = SigningKey::generate(&mut rng);

        let id = |sk: &SigningKey| MemberId::from(&sk.verifying_key());
        let owner_id = id(&owner_sk);
        let secrets: HashMap<u32, [u8; 32]> = HashMap::new();

        let members = MembersV1 {
            members: vec![
                authorized_member(&owner_sk, &mod_sk.verifying_key()),
                authorized_member(&owner_sk, &viewer_sk.verifying_key()),
                authorized_member(&owner_sk, &impostor_sk.verifying_key()),
            ],
        };
        let member_info = MemberInfoV1 {
            member_info: vec![
                signed_member_info(&owner_sk, "Room Owner", vec![id(&mod_sk)]),
                signed_member_info(&mod_sk, real, vec![]),
                signed_member_info(&viewer_sk, "Viewer", vec![]),
                signed_member_info(&impostor_sk, &clone, vec![]),
            ],
        };
        let badges =
            deputy_badges_for_viewer(&members, &member_info, &secrets, owner_id, id(&viewer_sk));
        assert!(
            badges.contains_key(&id(&mod_sk)),
            "precondition: the CJK-named moderator carries a shield"
        );
        let checker = impersonation_checker_for_viewer(&member_info, &secrets, owner_id, &badges);

        let warning = impersonation_warning_for_display(&checker, id(&impostor_sk), &clone, None)
            .expect("an IVS clone of a moderator's name must be flagged");
        assert_eq!(
            warning.tier,
            ConfusableTier::Identical,
            "an IVS clone renders as the SAME string, so it is a tier-1 match, \
             not a near-miss (which this UI does not render)"
        );
        assert_eq!(warning.impersonated.display_name, real);

        // And the real moderator is untouched, so the fold has not simply made
        // everything match.
        assert_eq!(
            impersonation_warning_for_display(&checker, id(&mod_sk), real, None),
            None
        );
        assert_eq!(
            impersonation_warning_for_display(&checker, id(&viewer_sk), "Viewer", None),
            None
        );
    }

    /// **Wiring pin.** The warning only protects anyone if the surfaces actually
    /// render it. Both go through `impersonation_warning_for_display`, and both
    /// must build the checker OUTSIDE their per-member loop — rebuilding it per
    /// member re-folds every protected name (and, in a private room, re-unseals
    /// every protected nickname) once per row.
    ///
    /// Source-scrape, because these are Dioxus component trees with no headless
    /// harness in this crate. Scans the WHOLE file rather than cutting at
    /// `#[cfg(test)]`: `conversation.rs` has an earlier `#[cfg(test)]` block, so
    /// a cut would silently skip the code this pins (the mistake
    /// `display_name::nickname_render_paths_go_through_display_nickname`
    /// documents).
    #[test]
    fn impersonation_warning_is_wired_into_every_render_surface() {
        let members_src = include_str!("members.rs");
        let conversation = include_str!("conversation.rs");

        /// The source between two anchors, so a check is scoped to ONE
        /// function rather than the whole file.
        ///
        /// The whole-file version of this test PASSED against a mutation that
        /// deleted the `MemberList` call site, because `members.rs` also
        /// contains the function's own DEFINITION and its tests. Scoping is
        /// the entire point — do not widen these ranges.
        /// Whitespace-insensitive form, so an argument-list pin survives
        /// `cargo fmt` rewrapping a call across different line breaks while
        /// still failing if an ARGUMENT changes.
        fn squashed(src: &str) -> String {
            src.split_whitespace().collect::<Vec<_>>().join(" ")
        }

        fn between<'a>(src: &'a str, from: &str, to: &str, what: &str) -> &'a str {
            let start = src
                .find(from)
                .unwrap_or_else(|| panic!("anchor {from:?} not found ({what})"));
            let end = src[start..]
                .find(to)
                .unwrap_or_else(|| panic!("anchor {to:?} not found after {from:?} ({what})"))
                + start;
            &src[start..end]
        }

        // --- Newcomer rows -----------------------------------------------
        // The Newcomers group asks the same question for the same reason: a
        // newcomer may take any name, so one named like the owner or a deputy
        // must carry the warning. Scoped to `newcomer_rows`.
        let newcomer_rows_src = between(
            members_src,
            "fn newcomer_rows(",
            "#[component]\npub fn MemberList()",
            "newcomer_rows",
        );
        assert!(
            squashed(newcomer_rows_src).contains(
                "impersonation_warning_for_display( &impersonation, n.id, &name, \
                 privilege_in_view(n.id, owner_id, &deputy_badges), )"
            ),
            "newcomer rows no longer pass the newcomer's own id (and privilege) \
             to `impersonation_warning_for_display`"
        );
        let checker_at = newcomer_rows_src
            .find("impersonation_checker_for_viewer(")
            .expect("newcomer_rows builds an impersonation checker");
        assert!(
            checker_at
                < newcomer_rows_src
                    .find(".map(|n|")
                    .expect("the per-newcomer loop"),
            "the checker must be built once, before the per-newcomer loop"
        );
        let render = between(
            members_src,
            "for row in newcomer_list {",
            "// Action buttons - fixed at bottom",
            "newcomer row render",
        );
        assert!(
            render.contains("newcomer-impersonation-warning") && render.contains("row.warning"),
            "the newcomer row no longer renders its impersonation warning"
        );

        // --- Member list -------------------------------------------------
        let member_memo = between(
            members_src,
            "pub fn MemberList()",
            "let handle_member_click",
            "MemberList memo",
        );
        assert!(
            member_memo.contains("impersonation_warning_for_display("),
            "MemberList no longer computes an impersonation warning, so the \
             member list shows no warning however confusable a name is"
        );
        // **The ARGUMENTS, not just the call.** Swapping `member_id` for
        // `self_member_id` here compiles and passes every behavioural test in
        // this file, and puts ⚠ on the genuine owner and every genuine
        // moderator — the worst mutation this feature has, and the one a
        // bare `contains("impersonation_warning_for_display(")` cannot see.
        assert!(
            squashed(member_memo).contains(
                "impersonation_warning_for_display( &impersonation, member_id, &nickname, \
                 privilege_in_view(member_id, owner_id, &deputy_badges), )"
            ),
            "the member row no longer passes `member_id` (and that row's own \
             privilege) to `impersonation_warning_for_display`. Passing any \
             other id flags the genuine owner and every genuine moderator"
        );
        assert!(
            member_memo.contains("impersonation_checker_for_viewer("),
            "MemberList no longer builds an impersonation checker"
        );
        // Built ONCE, before the per-member loop — not per row, which would
        // re-fold every protected name (and re-unseal every protected
        // nickname in a private room) for each member.
        assert!(
            between(
                member_memo,
                "pub fn MemberList()",
                "for &member_id in &ordered_ids",
                "MemberList per-member loop",
            )
            .contains("impersonation_checker_for_viewer("),
            "MemberList must build the impersonation checker BEFORE the \
             per-member loop, not inside it"
        );
        // ...and the row must actually RENDER it. A warning computed but not
        // rendered protects nobody.
        assert!(
            between(
                members_src,
                "fn member_display_parts(",
                "\n/// Order member IDs",
                "member_display_parts",
            )
            .contains("WARNING_GLYPH"),
            "the member row no longer renders the warning glyph"
        );
        // ...and it must stay ADDRESSABLE. Without a test id the only handle a
        // browser spec has on this badge is glyph-matching ⚠ inside
        // `member-item-{id}`, which rots the moment the row gains any other
        // symbol. Mirrors the conversation side's
        // `message-author-impersonation-warning`, asserted below.
        assert!(
            between(
                members_src,
                "fn member_display_parts(",
                "\n/// Order member IDs",
                "member_display_parts",
            )
            .contains("\"member-list-impersonation-warning\""),
            "the member-list warning lost its `data-testid`, so a Playwright \
             spec can only reach it by glyph-matching. The id must be on the \
             WARNING tag specifically — on the wrong badge it is worse than \
             none, because the spec then passes against the shield"
        );
        assert!(
            between(
                members_src,
                "pub fn MemberList()",
                "// Action buttons",
                "MemberList render",
            )
            .contains("\"data-testid\": \"{tag.test_id}\""),
            "the member row no longer emits each tag's `data-testid`"
        );

        // --- Message author line ------------------------------------------
        let group_fn = between(
            conversation,
            "fn group_messages(",
            "\n/// A join notice's names",
            "group_messages",
        );
        assert!(
            group_fn.contains("impersonation_warning_for_display("),
            "`group_messages` no longer computes an impersonation warning, so \
             message author lines show no warning"
        );
        // Same mutation, same blast radius: `author_id` -> `self_member_id`
        // compiles, passes, and brands the real owner and every real
        // moderator across the whole conversation.
        assert!(
            squashed(group_fn).contains(
                "impersonation_warning_for_display( impersonation, author_id, &author_name, \
                 privilege_in_view(author_id, owner_id, deputy_badges), )"
            ),
            "the author line no longer passes `author_id` (and that author's \
             own privilege) to `impersonation_warning_for_display`"
        );
        assert!(
            !group_fn.contains("impersonation_checker_for_viewer("),
            "`group_messages` builds the checker itself; it must receive one \
             built once per render, or the protected set is refolded for \
             every message"
        );
        assert!(
            conversation.contains("impersonation_checker_for_viewer("),
            "the conversation no longer builds an impersonation checker"
        );
        // The rendered element, anchored on its call, and the glyph it renders
        // (the browser side is impersonation-warning.spec.ts).
        let author_warning = between(
            conversation,
            "name_mark(\"message-author-impersonation-warning\"",
            "\n",
            "author-line warning element",
        );
        assert!(
            author_warning.contains("WARNING_GLYPH"),
            "the message author line no longer renders the warning glyph"
        );

        // --- Member-info modal -------------------------------------------
        //
        // The THIRD surface (freenet/river#494), and the only one that renders
        // the sentence as visible text — which is the whole reason it exists,
        // since `title=` does not fire on touch. Its own file pins the
        // ARGUMENTS and the visible-text shape; what belongs here is the
        // cross-surface claim this test is named for, so that dropping the
        // modal fails the same test that would catch dropping either of the
        // other two.
        // Cut at the modal's own test module: the needle below also appears
        // inside `modal_passes_the_target_id_and_the_targets_own_privilege`'s
        // argument pin, so scanning the whole file would make this assertion
        // unfailable. (`member_info_modal.rs` has exactly one `#[cfg(test)]`,
        // unlike `conversation.rs` above.)
        let modal_src = include_str!("members/member_info_modal.rs");
        let modal = &modal_src[..modal_src
            .find("#[cfg(test)]")
            .expect("member_info_modal.rs should have a `#[cfg(test)]` block")];
        assert!(
            modal.contains("impersonation_warning_for_display("),
            "the member-info modal no longer computes an impersonation \
             warning, so a phone user has no surface that explains the ⚠"
        );
        assert!(
            modal.contains("\"data-testid\": \"member-info-impersonation-explanation\""),
            "the member-info modal no longer renders the warning's explanation \
             element"
        );

        // --- Reaction owner list (freenet/river#714) ---------------------
        let marks = between(
            conversation,
            "fn reaction_owner_marks(",
            "\n#[component]\nfn MessageGroupComponent(",
            "reaction_owner_marks",
        );
        assert!(
            squashed(marks).contains(
                "impersonation_warning_for_display( impersonation, reactor_id, display_name, \
                 privilege_in_view(reactor_id, owner_id, deputy_badges), )"
            ),
            "the reactor list helper no longer passes the reactor's own id"
        );
        assert!(
            squashed(conversation).contains(
                "reaction_owner_marks( *reactor_id, &name, impersonation, owner_id, \
                 deputy_badges, )"
            ),
            "the reactor list call site no longer passes `*reactor_id`. Passing \
             the viewer id would flag the real owner"
        );
        // The element is rendered by `reactor_marks`, which a chip's reactor
        // list calls.
        let reactor_marks = between(conversation, "fn reactor_marks(", "\n}\n", "reactor_marks");
        assert!(
            reactor_marks.contains("name_mark(\"reaction-owner-impersonation-warning\""),
            "the reactor list no longer renders the warning element"
        );
        assert!(
            conversation.contains("{reactor_marks(reactor)}"),
            "a reaction chip's reactor list no longer renders a reactor's marks"
        );
    }

    /// #768 review A7: the import modal's fallible signal reads follow
    /// dioxus-signal-safety.md: the anchor first, a nudge on every degraded
    /// branch (ROOMS, the journal-gate version, the load state). Otherwise a
    /// contended read leaves the modal unsubscribed and Import disabled.
    #[test]
    fn the_import_modal_anchors_and_nudges_its_fallible_reads() {
        let src: String = crate::util::strip_comments(include_str!("members.rs"))
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let anchor = src
            .find("crate::util::signal_guard::anchor();ifROOMS.try_read().is_err(){")
            .expect("anchor before the ROOMS read");
        let body = &src[anchor..anchor + 1200];
        assert!(body.contains("JOURNAL_GATE_VERSION.try_read().is_err(){crate::util::signal_guard::schedule_nudge();}"));
        assert!(body.contains("Err(_)=>{crate::util::signal_guard::schedule_nudge();false}"));
        assert!(
            body.matches("schedule_nudge();").count() >= 3,
            "every fallible read nudges"
        );
    }

    mod newcomer_rows_tests {
        use super::super::*;
        use ed25519_dalek::{Signer, SigningKey};
        use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
        use river_core::room_state::provisional::{
            AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalMember,
        };

        fn key(n: u8) -> SigningKey {
            SigningKey::from_bytes(&[n; 32])
        }

        fn id(n: u8) -> MemberId {
            MemberId::from(&key(n).verifying_key())
        }

        fn entry(sk: &SigningKey) -> AuthorizedProvisionalMember {
            AuthorizedProvisionalMember {
                provisional: ProvisionalMember {
                    member_vk: sk.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                signature: sk.sign(b"test"),
            }
        }

        /// A public room owned by key 1, nicknamed "Nick", with newcomers 5, 6 and
        /// 7 in that order. Everyone is nameless except where a test names them.
        fn room() -> (crate::room_data::RoomData, VerifyingKey) {
            let owner = key(1);
            let mut rooms = crate::room_data::Rooms {
                map: HashMap::new(),
                current_room_key: None,
                removed_rooms: HashSet::new(),
                notification_modes: HashMap::new(),
                migrated_rooms: Vec::new(),
                room_order: Vec::new(),
            };
            let vk =
                rooms.create_new_room_with_name(owner.clone(), "R".into(), "Nick".into(), false);
            let mut room = rooms.map.remove(&vk).expect("the room");
            for n in [5, 6, 7] {
                room.room_state.provisional.entries.push(entry(&key(n)));
            }
            (room, vk)
        }

        fn name(room: &mut crate::room_data::RoomData, n: u8, text: &str) {
            room.room_state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new(
                    MemberInfo::new_public(id(n), 1, text.into()),
                    &key(n),
                ));
        }

        /// `newcomer_rows` reads the avatar salt, a global signal.
        fn in_runtime(f: impl FnOnce()) {
            let dom = VirtualDom::new(|| rsx! {});
            dom.in_scope(ScopeId::ROOT, f);
        }

        fn ids(rows: &[NewcomerRow]) -> Vec<MemberId> {
            rows.iter().map(|r| r.id).collect()
        }

        /// The reader's own row first, the rest in the room's order, and a
        /// newcomer who published no name reads as an unknown member.
        #[test]
        fn own_row_first_then_the_rooms_order_and_nameless_newcomers_are_unknown() {
            in_runtime(|| {
                let (mut room, owner) = room();
                room.self_sk = Some(key(7));
                let rows = newcomer_rows(&room, &owner, &HashMap::new());
                assert_eq!(ids(&rows), vec![id(7), id(5), id(6)]);
                assert!(rows[0].is_self && !rows[1].is_self && !rows[2].is_self);
                assert!(rows
                    .iter()
                    .all(|r| r.name == crate::util::display_name::UNKNOWN_MEMBER));
                // A newcomer is not offered a ban, on anyone.
                assert!(rows.iter().all(|r| !r.can_ban));
            });
        }

        /// Only the owner (or the owner's deputy) with a key to sign with is offered
        /// the ban: a device that holds just the public key is not.
        #[test]
        fn the_ban_needs_the_owner_or_a_deputy_and_a_signing_key() {
            in_runtime(|| {
                let (mut room, owner) = room();
                room.self_sk = Some(key(1));
                let rows = newcomer_rows(&room, &owner, &HashMap::new());
                assert!(rows.iter().all(|r| r.can_ban && !r.is_self));
                // The same owner, but this device holds only the public half.
                room.self_sk = None;
                room.self_vk = Some(key(1).verifying_key());
                let rows = newcomer_rows(&room, &owner, &HashMap::new());
                assert_eq!(rows.len(), 3);
                assert!(rows.iter().all(|r| !r.can_ban), "no key to sign with");
            });
        }

        #[test]
        fn the_search_keeps_the_newcomers_whose_name_matches() {
            in_runtime(|| {
                let (mut room, owner) = room();
                name(&mut room, 5, "Alice");
                name(&mut room, 6, "Bob");
                let rows = newcomer_rows(&room, &owner, &HashMap::new());
                assert_eq!(rows.len(), 3);
                assert_eq!(ids(&filter_newcomer_rows(rows.clone(), "")), ids(&rows));
                assert_eq!(ids(&filter_newcomer_rows(rows.clone(), "ali")), vec![id(5)]);
                assert_eq!(ids(&filter_newcomer_rows(rows.clone(), "b")), vec![id(6)]);
                assert!(filter_newcomer_rows(rows, "zzz").is_empty());
            });
        }

        /// freenet/river#1213: two newcomers whose names fold together both carry
        /// a member-ID tag, and so does a newcomer who takes the owner's name
        /// (the owner's own row carries it in the member list). A newcomer with
        /// a unique name, and one with no name at all, carries none.
        #[test]
        fn newcomers_with_colliding_names_carry_member_id_tags() {
            in_runtime(|| {
                let (mut r, owner) = room();
                name(&mut r, 5, "Ravon");
                name(&mut r, 6, "RAV0N");
                let rows = newcomer_rows(&r, &owner, &HashMap::new());
                let by_id = |n: u8| rows.iter().find(|r| r.id == id(n)).expect("row").clone();
                let (a, b) = (by_id(5), by_id(6));
                assert!(a.id_tag.is_some() && b.id_tag.is_some(), "symmetric");
                assert_ne!(a.id_tag, b.id_tag);
                assert!(
                    id(5).to_string().starts_with(a.id_tag.as_deref().unwrap()),
                    "the tag is the start of the member ID"
                );
                assert_eq!(by_id(7).id_tag, None, "no name, no tag");

                let (mut r, owner) = room();
                name(&mut r, 5, "nick"); // the owner is "Nick"
                name(&mut r, 6, "Somebody");
                let rows = newcomer_rows(&r, &owner, &HashMap::new());
                let by_id = |n: u8| rows.iter().find(|r| r.id == id(n)).expect("row").clone();
                assert!(by_id(5).id_tag.is_some(), "collides with the owner");
                assert_eq!(by_id(6).id_tag, None);
            });
        }

        /// A newcomer named like the room owner is warned about, exactly as a member
        /// or a conversation author would be; an honest name is not.
        #[test]
        fn a_newcomer_named_like_the_owner_carries_the_impersonation_warning() {
            in_runtime(|| {
                let (mut room, owner) = room();
                name(&mut room, 5, "Nick"); // the owner's own nickname
                name(&mut room, 6, "Somebody Else");
                room.self_sk = Some(key(7));
                let rows = newcomer_rows(&room, &owner, &HashMap::new());
                let by_id = |n: u8| rows.iter().find(|r| r.id == id(n)).expect("row");
                assert!(by_id(5).warning.is_some(), "named like the owner");
                assert!(by_id(6).warning.is_none());
                assert!(by_id(7).warning.is_none());
            });
        }
    }

    /// freenet/river#1218: what Back up identity offers for each kind of identity.
    mod export_identity_decision {
        use super::super::{export_identity, ExportOutcome, ExportRefusal};
        use ed25519_dalek::{Signer, SigningKey};
        use river_core::room_state::identity::IdentityExport;
        use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
        use river_core::room_state::provisional::{
            AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalMember,
        };

        fn owner() -> SigningKey {
            SigningKey::from_bytes(&[7u8; 32])
        }

        /// A room held by `me` (not the owner), with nothing about `me` in it.
        fn room(me: &SigningKey) -> crate::room_data::RoomData {
            let mut room = crate::room_data::test_minimal_room_data(owner().verifying_key());
            room.self_sk = Some(me.clone());
            room
        }

        fn invited(me: &SigningKey) -> AuthorizedMember {
            let owner = owner();
            AuthorizedMember::new(
                Member {
                    owner_member_id: MemberId::from(&owner.verifying_key()),
                    invited_by: MemberId::from(&owner.verifying_key()),
                    member_vk: me.verifying_key(),
                },
                &owner,
            )
        }

        fn newcomer_entry(me: &SigningKey) -> AuthorizedProvisionalMember {
            AuthorizedProvisionalMember {
                provisional: ProvisionalMember {
                    member_vk: me.verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                signature: me.sign(b"test"),
            }
        }

        fn token(outcome: ExportOutcome) -> IdentityExport {
            match outcome {
                ExportOutcome::Token(t) => {
                    IdentityExport::from_armored_string(&t).expect("a token that imports")
                }
                other => panic!("expected a token, got {other:?}"),
            }
        }

        #[test]
        fn a_newcomer_is_told_a_sponsor_is_needed_and_gets_no_token() {
            let me = SigningKey::from_bytes(&[3u8; 32]);
            let mut room = room(&me);
            room.room_state
                .provisional
                .entries
                .push(newcomer_entry(&me));
            assert_eq!(
                export_identity(&room),
                ExportOutcome::Refused(ExportRefusal::Newcomer)
            );
            let text = ExportRefusal::Newcomer.message();
            assert!(text.contains("once a member sponsors you"), "{text}");
        }

        /// The line under Back up identity says what the backup is for to someone who
        /// can make one, when it becomes possible to a newcomer, and nothing when the
        /// dialog's refusal already says why not.
        #[test]
        fn the_hint_under_the_button_follows_what_a_backup_would_do() {
            use super::super::{backup_hint_for, BACKUP_HINT_MEMBER, BACKUP_HINT_NEWCOMER};
            let me = SigningKey::from_bytes(&[3u8; 32]);
            // A member the room lists: a token is possible.
            let mut member = room(&me);
            member.self_authorized_member = Some(invited(&me));
            assert!(matches!(export_identity(&member), ExportOutcome::Token(_)));
            assert_eq!(backup_hint_for(&member), Some(BACKUP_HINT_MEMBER));
            // A newcomer: not yet.
            let mut newcomer = room(&me);
            newcomer
                .room_state
                .provisional
                .entries
                .push(newcomer_entry(&me));
            assert_eq!(backup_hint_for(&newcomer), Some(BACKUP_HINT_NEWCOMER));
            // Neither listed nor a newcomer, or no key here: no hint.
            assert_eq!(backup_hint_for(&room(&me)), None);
            let mut keyless = newcomer.clone();
            keyless.self_sk = None;
            keyless.self_vk = Some(me.verifying_key());
            assert_eq!(backup_hint_for(&keyless), None);
        }

        #[test]
        fn the_wording_is_plain() {
            use super::super::{BACKUP_EXPLAINER, BACKUP_HINT_MEMBER, BACKUP_HINT_NEWCOMER};
            for text in [BACKUP_EXPLAINER, BACKUP_HINT_MEMBER, BACKUP_HINT_NEWCOMER] {
                assert!(!text.contains('\u{2014}'), "{text}: no em-dash");
            }
            // What the explanation has to say.
            assert!(BACKUP_EXPLAINER.contains("this room only"));
            assert!(BACKUP_EXPLAINER.contains("does not sign you out"));
            // A reinstall or upgrade keeps the node's data, so it is not named as a cause.
            assert!(!BACKUP_EXPLAINER.to_lowercase().contains("reinstall"));
            assert!(BACKUP_EXPLAINER.contains("if your node's data is lost"));
        }

        #[test]
        fn someone_neither_listed_nor_a_newcomer_gets_the_plain_refusal() {
            let me = SigningKey::from_bytes(&[3u8; 32]);
            assert_eq!(
                export_identity(&room(&me)),
                ExportOutcome::Refused(ExportRefusal::NoMembership)
            );
            // Another key's newcomer entry does not make me one.
            let mut room = room(&me);
            let other = SigningKey::from_bytes(&[4u8; 32]);
            room.room_state
                .provisional
                .entries
                .push(newcomer_entry(&other));
            assert_eq!(
                export_identity(&room),
                ExportOutcome::Refused(ExportRefusal::NoMembership)
            );
        }

        #[test]
        fn no_signing_key_is_refused_before_anything_else() {
            let me = SigningKey::from_bytes(&[3u8; 32]);
            let mut room = room(&me);
            room.room_state
                .provisional
                .entries
                .push(newcomer_entry(&me));
            room.self_sk = None;
            room.self_vk = Some(me.verifying_key());
            assert_eq!(
                export_identity(&room),
                ExportOutcome::Refused(ExportRefusal::NoSigningKey)
            );
        }

        #[test]
        fn members_and_owners_get_a_token_that_imports() {
            let me = SigningKey::from_bytes(&[3u8; 32]);
            // Listed in the room's members, invited by the owner.
            let mut listed = room(&me);
            listed.room_state.members.members.push(invited(&me));
            assert_eq!(
                token(export_identity(&listed)).signing_key.verifying_key(),
                me.verifying_key()
            );
            // A cached record wins even while a newcomer entry for the same
            // key is still in the room (sponsored, state not caught up).
            let mut cached = room(&me);
            cached.self_authorized_member = Some(invited(&me));
            cached
                .room_state
                .provisional
                .entries
                .push(newcomer_entry(&me));
            assert_eq!(
                token(export_identity(&cached)).authorized_member,
                invited(&me)
            );
            // The owner signs their own record.
            let owner_room = room(&owner());
            assert_eq!(
                token(export_identity(&owner_room)).room_owner,
                owner().verifying_key()
            );
        }

        /// The token is the private key, so `Debug` never prints it.
        #[test]
        fn debug_never_shows_the_token() {
            let me = SigningKey::from_bytes(&[3u8; 32]);
            let mut listed = room(&me);
            listed.room_state.members.members.push(invited(&me));
            let outcome = export_identity(&listed);
            let ExportOutcome::Token(token) = &outcome else {
                panic!("a token");
            };
            let printed = format!("{outcome:?}");
            assert_eq!(printed, "Token(<hidden>)");
            assert!(!printed.contains(&token[40..80]));
            assert_eq!(
                format!("{:?}", ExportOutcome::Refused(ExportRefusal::Newcomer)),
                "Refused(Newcomer)"
            );
        }

        #[test]
        fn refusal_messages_are_plain() {
            for why in [
                ExportRefusal::NoSigningKey,
                ExportRefusal::Newcomer,
                ExportRefusal::PrunedNewcomer,
                ExportRefusal::NoMembership,
            ] {
                let text = why.message();
                assert!(!text.contains("Try sending a message"), "{text}");
                assert!(!text.contains('\u{2014}'), "no em-dash: {text}");
                assert!(!text.contains("-----BEGIN"), "{text}");
            }
        }

        /// The rendered dialog shows a token field and Copy only for a token.
        /// A source check, since the modal itself needs a Dioxus runtime.
        #[test]
        fn copy_and_the_token_field_render_only_for_a_token() {
            let raw = include_str!("members.rs");
            let src = &raw[..raw.find("mod tests {").expect("a test module")];
            let start = src
                .find("fn ExportIdentityModal(")
                .expect("the export modal");
            let body = &src[start..];
            let body = &body[..body.find("\n}\n").expect("end of the modal")];
            let gate = body
                .find("if let Some(token_text) = token_text {")
                .expect("the token field is gated on a token");
            let field = body
                .find("\"export-identity-token\"")
                .expect("the token field");
            assert!(gate < field, "the token field sits inside the token gate");
            let copy_gate = body.find("if has_token {").expect("Copy is gated");
            let copy = body
                .find("\"export-identity-copy\"")
                .expect("the Copy button");
            assert!(copy_gate < copy, "Copy sits inside its gate");
            assert_eq!(
                body.matches("copy_to_clipboard(").count(),
                1,
                "one copy site"
            );
        }
    }

    /// freenet/river#1218: which pasted text Import ID hands to the decoder.
    mod import_text_classification {
        use super::super::{
            could_be_identity_token, parse_pasted_token, BASE58_ALPHABET, MIN_BARE_TOKEN_LEN,
            NOT_AN_IDENTITY_TOKEN,
        };
        use ed25519_dalek::SigningKey;
        use river_core::room_state::identity::IdentityExport;
        use river_core::room_state::member::{AuthorizedMember, Member, MemberId};

        fn real_token() -> String {
            let owner = SigningKey::from_bytes(&[7u8; 32]);
            let owner_id = MemberId::from(&owner.verifying_key());
            IdentityExport {
                room_owner: owner.verifying_key(),
                signing_key: owner.clone(),
                authorized_member: AuthorizedMember::new(
                    Member {
                        owner_member_id: owner_id,
                        invited_by: owner_id,
                        member_vk: owner.verifying_key(),
                    },
                    &owner,
                ),
                invite_chain: vec![],
                member_info: None,
                room_name: None,
                self_nickname: None,
                invitation_secrets: Default::default(),
            }
            .to_armored_string()
        }

        #[test]
        fn a_sentence_is_not_a_token() {
            for text in [
                "Cannot export: membership data not available. Try sending a message first.",
                "hello there",
                "Hello",
                "-----END RIVER IDENTITY-----\nsome words",
            ] {
                assert!(!could_be_identity_token(text), "{text:?}");
            }
        }

        /// A short word that happens to be all base58 is not taken for a bare
        /// token: a bare token must be at least `MIN_BARE_TOKEN_LEN` long, far
        /// below the shortest real token.
        #[test]
        fn a_short_base58_word_is_not_a_bare_token() {
            for word in ["Thanks", "abc", "Yes", "ok", "Test123"] {
                assert!(
                    word.chars().all(|c| BASE58_ALPHABET.contains(c)),
                    "{word} is all base58"
                );
                assert!(!could_be_identity_token(word), "{word:?}");
            }
            let just_short = "2".repeat(MIN_BARE_TOKEN_LEN - 1);
            assert!(!could_be_identity_token(&just_short));
            assert!(could_be_identity_token(&"2".repeat(MIN_BARE_TOKEN_LEN)));
            // The shortest real token (an owner's, nothing optional) is far longer.
            let body: String = real_token()
                .lines()
                .filter(|l| !l.starts_with("-----"))
                .collect();
            assert!(
                body.len() > 3 * MIN_BARE_TOKEN_LEN,
                "a real token's body is {} characters",
                body.len()
            );
        }

        #[test]
        fn real_tokens_still_go_to_the_decoder() {
            let token = real_token();
            assert!(could_be_identity_token(&token));
            IdentityExport::from_armored_string(&token).expect("imports");
            // Pasted with surrounding blank lines and indentation.
            assert!(could_be_identity_token(&format!(
                "\n  {}\n\n",
                token.replace('\n', "\n  ")
            )));
            // A bare token with the armor lines left off, which the decoder accepts.
            let bare: String = token
                .lines()
                .filter(|l| !l.starts_with("-----"))
                .collect::<Vec<_>>()
                .join("\n");
            IdentityExport::from_armored_string(&bare).expect("the decoder takes a bare token");
            assert!(could_be_identity_token(&bare));
            // A token whose body was damaged still reaches the decoder, which
            // says what is wrong with it.
            assert!(could_be_identity_token(
                "-----BEGIN RIVER IDENTITY-----\nnot base58 at all\n-----END RIVER IDENTITY-----"
            ));
        }

        #[test]
        fn the_alphabet_is_the_decoders() {
            assert!(bs58::decode(BASE58_ALPHABET).into_vec().is_ok());
            for c in (0x21u8..0x7f).map(char::from) {
                let ours = BASE58_ALPHABET.contains(c);
                let theirs = bs58::decode(c.to_string()).into_vec().is_ok();
                assert_eq!(ours, theirs, "{c:?}");
            }
        }

        /// A token saved by Notepad starts with a UTF-8 byte order mark. It is
        /// still a token, and decodes once the mark is taken off.
        #[test]
        fn a_token_after_a_byte_order_mark_is_still_a_token() {
            let token = format!("\u{feff}{}", real_token());
            assert!(could_be_identity_token(&token));
            parse_pasted_token(&token).expect("decodes without the mark");
            let bare: String = real_token()
                .lines()
                .filter(|l| !l.starts_with("-----"))
                .collect();
            assert!(could_be_identity_token(&format!("\u{feff}{bare}")));
            assert!(!could_be_identity_token("\u{feff}Thanks"));
        }

        /// `token` as other apps hand it back: a notes or chat app can lose or
        /// change the line breaks, swap in look-alike characters, or lose part of
        /// the marker lines.
        fn mangled(token: &str) -> Vec<(&'static str, String)> {
            let bare: Vec<&str> = token.lines().filter(|l| !l.starts_with("-----")).collect();
            assert!(bare.len() > 1, "premise: the token has line breaks to lose");
            vec![
                ("as exported", token.to_string()),
                ("flattened with spaces", token.replace('\n', " ")),
                ("flattened with nothing", token.replace('\n', "")),
                ("CRLF", token.replace('\n', "\r\n")),
                ("a blank line between lines", token.replace('\n', "\n\n")),
                ("no markers", bare.join("\n")),
                ("no markers, flattened with spaces", bare.join(" ")),
                ("no markers, flattened with nothing", bare.concat()),
                ("no-break spaces", token.replace(['\n', ' '], "\u{a0}")),
                ("zero-width spaces", token.replace('\n', "\u{200b}")),
                (
                    "a marker split over two lines",
                    token.replace("RIVER ", "RIVER\n"),
                ),
                ("dashes joined", token.replace("-----", "\u{2014}\u{2014}-")),
                ("last dashes missed", token[..token.len() - 3].to_string()),
                ("END cut short", token[..token.len() - 10].to_string()),
                (
                    "byte order mark, flattened",
                    format!("\u{feff}{}", token.replace('\n', " ")),
                ),
                ("rewrapped", token.replacen('\n', " ", 1)),
                ("text around it", format!("My token:\n{token} thanks")),
                (
                    "text around it, flattened",
                    format!("My token: {} (edited)", token.replace('\n', " ")),
                ),
                (
                    "BEGIN's last dashes missed",
                    token.replacen("IDENTITY-----", "IDENTITY", 1),
                ),
                (
                    "END's first dashes missed",
                    token.replace("-----END", "END"),
                ),
                ("no dashes", token.replace('-', "")),
                ("direction marks", format!("\u{202a}{token}\u{202c}")),
            ]
        }

        /// A notes app that lost the token's line breaks must not lose the
        /// identity: one line of it used to be read as an empty token.
        #[test]
        fn a_token_mangled_by_another_app_still_imports() {
            let token = real_token();
            let real = IdentityExport::from_armored_string(&token).unwrap();
            for (how, text) in mangled(&token) {
                let got = parse_pasted_token(&text).unwrap_or_else(|e| panic!("{how}: {e}"));
                assert_eq!(got.to_armored_string(), real.to_armored_string(), "{how}");
            }
        }

        /// Reading the text more leniently skips none of the decoder's checks.
        #[test]
        fn a_mangled_token_still_has_to_check_out() {
            let mut wrong_key = IdentityExport::from_armored_string(&real_token()).unwrap();
            wrong_key.signing_key = SigningKey::from_bytes(&[99; 32]);
            let mut forged = IdentityExport::from_armored_string(&real_token()).unwrap();
            forged.authorized_member.signature = ed25519_dalek::Signature::from_bytes(&[1; 64]);
            // An inviter in the chain whose own record nobody signed.
            let mut chain = IdentityExport::from_armored_string(&real_token()).unwrap();
            let mut link = chain.authorized_member.clone();
            link.signature = ed25519_dalek::Signature::from_bytes(&[1; 64]);
            chain.invite_chain.push(link);
            for (export, why) in [
                (wrong_key, "does not match"),
                (forged, "Invalid authorized_member signature"),
                (chain, "Invalid invite chain signature"),
            ] {
                for (how, text) in mangled(&export.to_armored_string()) {
                    let err = parse_pasted_token(&text).unwrap_err().to_string();
                    assert!(err.contains(why), "{how}: {err}");
                }
            }
            // Two tokens at once is not one token.
            let two = format!("{0} {0}", real_token());
            assert!(parse_pasted_token(&two).is_err());
        }

        /// Whatever the decoder took by itself still imports: it ignores any line that
        /// starts with five dashes, whatever the line says.
        #[test]
        fn everything_the_decoder_takes_still_imports() {
            let token = real_token();
            for text in [
                token.replace("-----BEGIN RIVER IDENTITY", "-----begin river identity"),
                token.replace("-----END RIVER IDENTITY-----", "-----END"),
                format!("{token} thanks"),
                format!("{token}\n----- sent from my phone"),
                format!("-----Original message-----\n{token}"),
            ] {
                IdentityExport::from_armored_string(&text).expect("premise: the decoder takes it");
                let got = parse_pasted_token(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
                assert_eq!(got.to_armored_string(), token);
            }
        }

        /// Text with dashes in it, or that names the markers, is still not a token.
        #[test]
        fn text_with_dashes_is_not_called_an_empty_token() {
            for text in [
                "-",
                "-----",
                "\u{2014}",
                "RIVER-ID",
                "T-R-Y",
                "END",
                "-----END RIVER IDENTITY-----\nsome words",
                NOT_AN_IDENTITY_TOKEN,
            ] {
                let err = parse_pasted_token(text).unwrap_err().to_string();
                assert_eq!(err, NOT_AN_IDENTITY_TOKEN, "{text:?}");
            }
            // A damaged token on one line gets the decoder's reason, not "empty".
            let damaged = "-----BEGIN RIVER IDENTITY----- not/base58 -----END RIVER IDENTITY-----";
            let err = parse_pasted_token(damaged).unwrap_err().to_string();
            assert!(err.contains("Base58"), "{err}");
        }

        /// An empty box and markers with nothing between them each say what to do.
        #[test]
        fn nothing_to_import_is_said_plainly() {
            for blank in ["", "  \n\t", "\u{feff}"] {
                let err = parse_pasted_token(blank).unwrap_err().to_string();
                assert_eq!(err, "Paste an identity token.", "{blank:?}");
            }
            for hollow in [
                "-----BEGIN RIVER IDENTITY-----\n-----END RIVER IDENTITY-----",
                "-----BEGIN RIVER IDENTITY----- -----END RIVER IDENTITY-----",
                "-----BEGIN RIVER IDENTITY-----",
            ] {
                let err = parse_pasted_token(hollow).unwrap_err().to_string();
                assert_eq!(
                    err,
                    "There is nothing between the BEGIN and END lines. \
                     Copy the whole token and try again.",
                    "{hollow:?}"
                );
            }
        }

        /// The same check is copied into the desktop app and riverctl (river-core
        /// is compiled into the contract and delegate WASM, and riverctl pins its
        /// published version, so it cannot live there). The three copies must
        /// stay byte-identical.
        #[test]
        fn the_token_check_is_identical_in_the_web_ui_desktop_app_and_riverctl() {
            fn block(name: &str, src: &str) -> String {
                let start = src
                    .find("// BEGIN identity token check")
                    .unwrap_or_else(|| panic!("{name}: no BEGIN marker"));
                let end = src[start..]
                    .find("// END identity token check")
                    .unwrap_or_else(|| panic!("{name}: no END marker"));
                src[start..start + end].to_string()
            }
            let web = block("web UI", include_str!("members.rs"));
            assert!(web.contains("pub fn could_be_identity_token("));
            for (name, src) in [
                (
                    "desktop app",
                    include_str!("../../../apps/river-app/src/rooms/identity.rs"),
                ),
                (
                    "riverctl",
                    include_str!("../../../cli/src/commands/identity.rs"),
                ),
            ] {
                assert_eq!(
                    block(name, src),
                    web,
                    "{name}'s copy differs from the web UI's"
                );
            }
        }

        #[test]
        fn the_message_says_what_a_token_looks_like() {
            assert!(NOT_AN_IDENTITY_TOKEN.contains("not a River identity token"));
            assert!(NOT_AN_IDENTITY_TOKEN.contains("-----BEGIN RIVER IDENTITY-----"));
            assert!(!NOT_AN_IDENTITY_TOKEN.contains("Base58"));
            assert!(!NOT_AN_IDENTITY_TOKEN.contains('\u{2014}'));
        }
    }
}
