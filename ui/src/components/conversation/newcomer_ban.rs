//! Banning a newcomer (a provisional member) from a message's menu.
//!
//! A newcomer who was admitted by proof of work, and has not been invited,
//! has no member record, so the member list cannot ban them as a member. Their
//! messages are one handle, which is why the ban lives on the message menu (the
//! desktop action cluster and the mobile sheet). The members panel's Newcomers
//! group also has a Ban button (`members.rs`) that bans the same way.
//!
//! Who may issue the ban is decided by the contract, in `provisional_step`
//! (P1, `common/src/room_state/provisional.rs`): the owner signs with the
//! owner key, and an owner deputy signs with the key of its member record.
//! [`BanContext`] mirrors that rule to decide what to offer, and
//! [`ban_verifies`] calls the contract's own signature check on the ban that
//! was built, so the two cannot drift unnoticed.

use crate::components::app::{mark_needs_sync, CURRENT_ROOM, ROOMS};
use crate::components::toast::show_toast;
use dioxus::logger::tracing::{error, info, warn};
use dioxus::prelude::*;
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_scaffold::ComposableState;
use river_core::room_state::member::MemberId;
use river_core::room_state::provisional::{
    AuthorizedProvisionalBan, ProvisionalBan, ProvisionalDelta,
};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::time::SystemTime;

/// The newcomer a ban is being confirmed for: the room, the target, and the
/// name shown in the dialog. Set by the menu, read by [`NewcomerBanDialog`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingNewcomerBan {
    pub(crate) room: VerifyingKey,
    pub(crate) target: MemberId,
    pub(crate) name: String,
}

pub(crate) static PENDING_NEWCOMER_BAN: GlobalSignal<Option<PendingNewcomerBan>> =
    Global::new(|| None);

/// Ask for confirmation before banning `target`.
pub(crate) fn request_ban(room: VerifyingKey, target: MemberId, name: String) {
    crate::util::defer(move || {
        *PENDING_NEWCOMER_BAN.write() = Some(PendingNewcomerBan { room, target, name });
    });
}

/// Why the menu does not offer "Ban newcomer" (shown when the action runs).
pub(crate) const NOT_ISSUER: &str = "Only the room owner or an owner deputy can ban a newcomer.";
const NOT_A_NEWCOMER: &str = "That author is not a newcomer.";
const ALREADY_BANNED: &str = "That newcomer is already banned.";
const NOT_YOU: &str = "You cannot ban yourself or the owner.";

/// What the menu needs to decide, per author, whether to offer the ban. Built
/// once per room update, so the member map is not rebuilt for every message
/// group. Absent for a reader who may not issue the ban.
pub(crate) struct BanContext {
    reader: MemberId,
    owner: MemberId,
    members: std::collections::HashSet<MemberId>,
    newcomers: std::collections::HashSet<MemberId>,
    banned: std::collections::HashSet<MemberId>,
}

impl BanContext {
    /// `Err` with the reason when `reader_vk` is not a key the contract
    /// accepts as a provisional-ban issuer: the owner's key, or the key of an
    /// owner deputy's member record.
    pub(crate) fn new(
        state: &ChatRoomStateV1,
        owner_vk: &VerifyingKey,
        reader_vk: Option<&VerifyingKey>,
    ) -> Result<Self, &'static str> {
        let reader_vk = reader_vk.ok_or(NOT_ISSUER)?;
        let owner = MemberId::from(owner_vk);
        let reader = MemberId::from(reader_vk);
        let by_id = state.members.members_by_member_id();
        let issuer = if reader == owner {
            reader_vk == owner_vk
        } else {
            by_id.get(&reader).is_some_and(|record| {
                record.member.member_vk == *reader_vk
                    && state.member_info.deputies_of(owner).contains(&reader)
            })
        };
        if !issuer {
            return Err(NOT_ISSUER);
        }
        Ok(Self {
            reader,
            owner,
            members: by_id.keys().copied().collect(),
            newcomers: state
                .provisional
                .entries
                .iter()
                .map(|e| MemberId::from(&e.provisional.member_vk))
                .collect(),
            banned: state
                .provisional
                .bans
                .iter()
                .map(|b| b.ban.target)
                .collect(),
        })
    }

    /// Why `author` cannot be banned, or `None` when the ban is offered: a
    /// provisional member (an entry, no member record) who is not the reader,
    /// the owner, or already banned.
    pub(crate) fn refusal(&self, author: MemberId) -> Option<&'static str> {
        if author == self.reader || author == self.owner {
            Some(NOT_YOU)
        } else if self.members.contains(&author) || !self.newcomers.contains(&author) {
            Some(NOT_A_NEWCOMER)
        } else if self.banned.contains(&author) {
            Some(ALREADY_BANNED)
        } else {
            None
        }
    }

    pub(crate) fn can_ban(&self, author: MemberId) -> bool {
        self.refusal(author).is_none()
    }
}

/// A newcomer the room holds: who they are and the key they signed with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Newcomer {
    pub(crate) id: MemberId,
    pub(crate) vk: VerifyingKey,
}

/// The room's newcomers (provisional members), in the room's order: those with
/// an entry and no member record, who are not the owner and not banned. The one
/// list the members panel and the conversation's "new" badge both read, so they
/// cannot disagree about who is a newcomer.
pub(crate) fn newcomers_of(state: &ChatRoomStateV1, owner_vk: &VerifyingKey) -> Vec<Newcomer> {
    let owner = MemberId::from(owner_vk);
    let members = state.members.members_by_member_id();
    let banned: std::collections::HashSet<MemberId> = state
        .provisional
        .bans
        .iter()
        .map(|b| b.ban.target)
        .collect();
    state
        .provisional
        .entries
        .iter()
        .map(|e| Newcomer {
            id: MemberId::from(&e.provisional.member_vk),
            vk: e.provisional.member_vk,
        })
        .filter(|n| n.id != owner && !members.contains_key(&n.id) && !banned.contains(&n.id))
        .collect()
}

/// The context for offering the ban to this reader in this room, or `None` when
/// it is not offered at all: the reader must be the owner or an owner deputy AND
/// this device must hold a key to sign it with (a device with only the public key
/// would offer a ban that always fails). The one rule both the message menu and
/// the members panel use.
pub(crate) fn ban_context_for(
    room_data: &crate::room_data::RoomData,
    owner_vk: &VerifyingKey,
) -> Option<BanContext> {
    BanContext::new(
        &room_data.room_state,
        owner_vk,
        room_data.self_verifying_key().as_ref(),
    )
    .ok()
    .filter(|_| room_data.signing_key().is_some())
}

/// The pending request, taken (cleared) only when it is still exactly `expected`:
/// a confirm click is handled in a deferred closure, and by then the question may
/// have been cancelled, answered, replaced by another, or closed by a room switch.
pub(crate) fn take_matching(
    pending: &mut Option<PendingNewcomerBan>,
    expected: &PendingNewcomerBan,
) -> Option<PendingNewcomerBan> {
    if pending.as_ref() == Some(expected) {
        pending.take()
    } else {
        None
    }
}

/// The reason the menu does not offer the ban on `author`, or `None`.
pub(crate) fn ban_refusal(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    reader_vk: Option<&VerifyingKey>,
    author: MemberId,
) -> Option<&'static str> {
    match BanContext::new(state, owner_vk, reader_vk) {
        Ok(ctx) => ctx.refusal(author),
        Err(why) => Some(why),
    }
}

/// The signed ban of `target` by the holder of `signing_key`.
pub(crate) fn build_ban(
    owner_vk: &VerifyingKey,
    signing_key: &SigningKey,
    target: MemberId,
    now: SystemTime,
) -> AuthorizedProvisionalBan {
    AuthorizedProvisionalBan::new(
        owner_vk,
        ProvisionalBan {
            banned_by: MemberId::from(&signing_key.verifying_key()),
            banned_at: now.into(),
            target,
        },
        signing_key,
    )
}

/// The contract's own check of `ban`'s signature against the issuer's key.
#[cfg(test)]
pub(crate) fn ban_verifies(
    ban: &AuthorizedProvisionalBan,
    owner_vk: &VerifyingKey,
    issuer_vk: &VerifyingKey,
) -> bool {
    ban.verify_signature(owner_vk, issuer_vk).is_ok()
}

/// What happened to a ban once it was applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BanOutcome {
    /// The merged state holds the ban and every ban held before it.
    Stands,
    /// The merged state holds the ban, but the ban cap pushed out the bans of
    /// these newcomers, who are no longer banned.
    StandsDroppingOthers(Vec<MemberId>),
    /// The merged state does not hold it (for example, cut by the ban cap).
    NotKept,
}

/// Compare the bans held `before` with those in the merged `state`.
pub(crate) fn outcome(
    before: &[AuthorizedProvisionalBan],
    state: &ChatRoomStateV1,
    ban: &AuthorizedProvisionalBan,
) -> BanOutcome {
    let held = |b: &AuthorizedProvisionalBan| state.provisional.bans.iter().any(|x| x.ban == b.ban);
    if !held(ban) {
        return BanOutcome::NotKept;
    }
    let mut dropped: Vec<MemberId> = before
        .iter()
        .filter(|b| !held(b))
        .map(|b| b.ban.target)
        .collect();
    dropped.sort();
    dropped.dedup();
    if dropped.is_empty() {
        BanOutcome::Stands
    } else {
        BanOutcome::StandsDroppingOthers(dropped)
    }
}

/// The text shown for each outcome.
pub(crate) fn outcome_message(name: &str, outcome: &BanOutcome) -> String {
    match outcome {
        BanOutcome::Stands => format!("Banned newcomer {name}."),
        BanOutcome::StandsDroppingOthers(dropped) => {
            let ids: Vec<String> = dropped.iter().map(|d| d.to_string()).collect();
            format!(
                "Banned {name}; the newcomer ban list is full, so the ban on {} was dropped.",
                ids.join(", ")
            )
        }
        BanOutcome::NotKept => format!(
            "The ban of {name} was not kept. The room holds a limited number of newcomer \
             bans, and this one was not among them."
        ),
    }
}

static IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sign and apply the ban, tell the user what came of it, and sync it.
/// One ban is in flight at a time: a second confirm while one runs does nothing.
fn execute(pending: PendingNewcomerBan) {
    use std::sync::atomic::Ordering;
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    let PendingNewcomerBan { room, target, name } = pending;
    crate::util::defer(move || {
        let mut result: Result<BanOutcome, String> = Err("That room is no longer open.".into());
        ROOMS.with_mut(|rooms| {
            let Some(room_data) = rooms.map.get_mut(&room) else {
                return;
            };
            let Some(sk) = room_data.signing_key().cloned() else {
                warn!("Cannot ban newcomer: no local signing key for this room");
                result = Err("This device has no signing key for the room.".into());
                return;
            };
            // The action boundary, as `BanButton` has: the menu hides the
            // item, but this function trusts its arguments, so it checks again.
            if let Some(why) = ban_refusal(
                &room_data.room_state,
                &room,
                Some(&sk.verifying_key()),
                target,
            ) {
                warn!("Refusing a newcomer ban: {why}");
                result = Err(why.to_string());
                return;
            }
            let ban = build_ban(&room, &sk, target, crate::util::get_current_system_time());
            let before = room_data.room_state.clone();
            let delta = ChatRoomStateV1Delta {
                provisional: Some(ProvisionalDelta {
                    entries: vec![],
                    bans: vec![ban.clone()],
                }),
                ..Default::default()
            };
            match room_data.room_state.apply_delta(
                &before,
                &ChatRoomParametersV1 { owner: room },
                &Some(delta),
            ) {
                Ok(()) => {
                    let o = outcome(&before.provisional.bans, &room_data.room_state, &ban);
                    info!("Applied newcomer ban for {:?}: {:?}", target, o);
                    result = Ok(o);
                }
                Err(e) => {
                    error!("Failed to apply newcomer ban: {:?}", e);
                    result = Err("The room did not accept the ban.".into());
                }
            }
        });
        match result {
            Ok(o) => {
                show_toast(outcome_message(&name, &o), None);
                if o != BanOutcome::NotKept {
                    mark_needs_sync(room);
                }
            }
            Err(why) => show_toast(format!("Could not ban {name}. {why}"), None),
        }
        IN_FLIGHT.store(false, Ordering::SeqCst);
    });
}

/// Whether the dialog is on screen, for the document-level Escape listener.
/// Set as the dialog renders, so Escape closes it from its first frame, before
/// focus has moved into it.
static DIALOG_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Escape closes the dialog wherever focus is: it is caught on the document in
/// the capture phase, so neither the element behind the dialog that still has
/// focus nor a key pressed before focus arrives can miss it.
#[cfg(target_arch = "wasm32")]
fn install_escape_listener() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use wasm_bindgen::{closure::Closure, JsCast};
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let cb = Closure::wrap(Box::new(move |evt: web_sys::Event| {
        if !DIALOG_SHOWN.load(Ordering::SeqCst) {
            return;
        }
        let key = js_sys::Reflect::get(&evt, &"key".into())
            .ok()
            .and_then(|k| k.as_string());
        if key.as_deref() != Some("Escape") || !dialog_on_top() {
            return;
        }
        evt.prevent_default();
        evt.stop_propagation();
        crate::util::defer(|| *PENDING_NEWCOMER_BAN.write() = None);
    }) as Box<dyn FnMut(web_sys::Event)>);
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        INSTALLED.store(false, Ordering::SeqCst);
        return;
    };
    let options = web_sys::AddEventListenerOptions::new();
    options.set_capture(true);
    if let Err(e) = doc.add_event_listener_with_callback_and_add_event_listener_options(
        "keydown",
        cb.as_ref().unchecked_ref(),
        &options,
    ) {
        warn!("newcomer ban dialog: addEventListener failed: {:?}", e);
        INSTALLED.store(false, Ordering::SeqCst);
        return;
    }
    // The dialog is mounted once, at the app root, for the life of the page.
    cb.forget();
}

#[cfg(not(target_arch = "wasm32"))]
fn install_escape_listener() {}

/// Whether the ban dialog is the topmost thing on screen: what is at the
/// middle of the viewport is inside it (its panel sits there). A modal opened
/// over it covers that point, and its Escape is left to it.
#[cfg(target_arch = "wasm32")]
fn dialog_on_top() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let (Some(doc), Ok(w), Ok(h)) = (
        window.document(),
        window.inner_width(),
        window.inner_height(),
    ) else {
        return false;
    };
    let (x, y) = (
        (w.as_f64().unwrap_or(0.0) / 2.0) as f32,
        (h.as_f64().unwrap_or(0.0) / 2.0) as f32,
    );
    doc.element_from_point(x, y)
        .and_then(|el| {
            el.closest("[data-testid=\"newcomer-ban-dialog\"]")
                .ok()
                .flatten()
        })
        .is_some()
}

/// The confirmation dialog for [`request_ban`], rendered once, by the app root
/// (the message menu and the members panel both open it; a pin keeps it to one
/// mount).
#[component]
pub(crate) fn NewcomerBanDialog() -> Element {
    use std::sync::atomic::Ordering;
    use_hook(install_escape_listener);
    let pending = PENDING_NEWCOMER_BAN.read().clone();
    DIALOG_SHOWN.store(false, Ordering::SeqCst);
    let Some(p) = pending else {
        return rsx! {};
    };
    // The question is about a room: when the reader moves to another one, it no
    // longer applies (its "from this room" would name the wrong room).
    if CURRENT_ROOM
        .try_read()
        .is_ok_and(|c| c.owner_key != Some(p.room))
    {
        crate::util::defer(move || *PENDING_NEWCOMER_BAN.write() = None);
        return rsx! {};
    }
    DIALOG_SHOWN.store(true, Ordering::SeqCst);
    let name = p.name.clone();
    let cancel = move || crate::util::defer(move || *PENDING_NEWCOMER_BAN.write() = None);
    rsx! {
        div {
            id: "newcomer-ban-dialog",
            "data-testid": "newcomer-ban-dialog",
            role: "dialog",
            "aria-modal": "true",
            "aria-labelledby": "newcomer-ban-title",
            tabindex: "-1",
            class: "fixed inset-0 bg-black/50 flex items-center justify-center z-50",
            onclick: move |_| cancel(),
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "newcomer-ban-dialog".to_string(),
                on_close: None,
            }
            // Escape: `install_escape_listener`, on the document.
            div {
                class: "bg-panel rounded-xl shadow-xl border border-border p-6 max-w-sm mx-4",
                onclick: move |e| e.stop_propagation(),
                h3 {
                    id: "newcomer-ban-title",
                    class: "text-[16px] font-semibold text-text mb-2",
                    "Ban newcomer?"
                }
                p { class: "text-text-muted text-[13px] mb-4",
                    "Ban "
                    span { class: "font-semibold", "{name}" }
                    " from this room? While the ban is held, this key is blocked from the room. The room keeps a limited number of newcomer bans, so an old ban can be dropped later."
                }
                div { class: "flex gap-3 justify-end",
                    button {
                        "data-testid": "newcomer-ban-cancel",
                        // Focus starts on the safe choice, so a key press does not
                        // ban by accident.
                        onmounted: move |cx| {
                            let element = cx.data();
                            crate::util::safe_spawn_local(async move {
                                let _ = element.set_focus(true).await;
                            });
                        },
                        class: "px-4 py-2 rounded-lg text-sm font-semibold text-text-secondary hover:text-text hover:bg-surface transition-colors",
                        onclick: move |_| cancel(),
                        "Cancel"
                    }
                    button {
                        "data-testid": "newcomer-ban-confirm",
                        class: "px-4 py-2 rounded-lg bg-danger hover:bg-danger-hover text-white transition-colors",
                        onclick: move |_| {
                            let p = p.clone();
                            crate::util::defer(move || {
                                // Still the question that was asked, or nothing: a
                                // closed or replaced request must not ban.
                                let taken = PENDING_NEWCOMER_BAN
                                    .with_mut(|current| take_matching(current, &p));
                                if let Some(p) = taken {
                                    execute(p);
                                }
                            });
                        },
                        "Ban newcomer"
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{AuthorizedMember, Member};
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

    fn member(owner: &SigningKey, sk: &SigningKey) -> AuthorizedMember {
        AuthorizedMember::new(
            Member {
                owner_member_id: MemberId::from(&owner.verifying_key()),
                invited_by: MemberId::from(&owner.verifying_key()),
                member_vk: sk.verifying_key(),
            },
            owner,
        )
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

    /// Owner 1, deputy 2, ordinary member 3, full-member author 4, newcomer 5.
    fn state() -> ChatRoomStateV1 {
        let owner = key(1);
        let mut s = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: MemberId::from(&owner.verifying_key()),
                    ..Default::default()
                },
                &owner,
            ),
            ..Default::default()
        };
        for n in [2, 3, 4] {
            s.members.members.push(member(&owner, &key(n)));
        }
        let mut owner_info = MemberInfo::new_public(id(1), 1, "o".into());
        owner_info.deputies = vec![id(2)];
        s.member_info
            .member_info
            .push(AuthorizedMemberInfo::new(owner_info, &owner));
        s.provisional.entries.push(entry(&key(5)));
        s
    }

    fn can(s: &ChatRoomStateV1, reader: u8, author: u8) -> bool {
        ban_refusal(
            s,
            &key(1).verifying_key(),
            Some(&key(reader).verifying_key()),
            id(author),
        )
        .is_none()
    }

    /// The room's newcomers: an entry, no member record, not the owner, not
    /// banned. Everything else is a member or nobody.
    #[test]
    fn newcomers_are_the_entries_without_a_member_record_who_are_not_banned() {
        let owner = key(1).verifying_key();
        let mut s = state();
        // 6: another newcomer; 4: a full member who also has an entry (a shadow
        // the room would drop); 1: an entry under the owner's key.
        s.provisional.entries.push(entry(&key(6)));
        s.provisional.entries.push(entry(&key(4)));
        s.provisional.entries.push(entry(&key(1)));
        let ids: Vec<MemberId> = newcomers_of(&s, &owner).into_iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![id(5), id(6)]);
        // A banned newcomer is not listed.
        s.provisional
            .bans
            .push(build_ban(&owner, &key(1), id(6), SystemTime::UNIX_EPOCH));
        let ids: Vec<MemberId> = newcomers_of(&s, &owner).into_iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![id(5)]);
        // The room with no entries has none.
        assert!(newcomers_of(&ChatRoomStateV1::default(), &owner).is_empty());
    }

    /// A deputy is a deputy of the OWNER. One appointed by an ordinary member is
    /// not an issuer, whatever that member's own standing.
    #[test]
    fn a_deputy_of_an_ordinary_member_is_not_offered_the_ban() {
        let mut s = state();
        // Member 3 (ordinary) appoints member 4 as its deputy.
        let mut info = MemberInfo::new_public(id(3), 1, "m".into());
        info.deputies = vec![id(4)];
        s.member_info
            .member_info
            .push(AuthorizedMemberInfo::new(info, &key(3)));
        assert!(can(&s, 2, 5), "the owner's deputy still can");
        assert!(!can(&s, 4, 5), "a deputy of an ordinary member");
        assert!(!can(&s, 3, 5), "the ordinary member who appointed it");
    }

    /// The confirmation dialog is mounted once, at the app root. A second mount
    /// would open it twice for one request; one inside the conversation is hidden
    /// on a phone while the members view is open.
    #[test]
    fn the_ban_dialog_is_mounted_exactly_once_at_the_app_root() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut mounts = Vec::new();
        for path in crate::util::source_scan::rust_files(&src_dir) {
            let source = std::fs::read_to_string(&path).expect("readable source");
            let prod = crate::util::source_scan::production_only(&source);
            for _ in prod.match_indices("NewcomerBanDialog {") {
                mounts.push(path.clone());
            }
        }
        assert_eq!(mounts.len(), 1, "mounts: {mounts:?}");
        assert!(mounts[0].ends_with("components/app.rs"), "{:?}", mounts[0]);
    }

    fn pending(target: u8) -> PendingNewcomerBan {
        PendingNewcomerBan {
            room: key(1).verifying_key(),
            target: id(target),
            name: format!("n{target}"),
        }
    }

    /// A confirm click bans only if the question is still the one that was asked.
    #[test]
    fn a_confirm_bans_only_the_question_still_pending() {
        let asked = pending(5);
        let mut cur = Some(asked.clone());
        assert_eq!(take_matching(&mut cur, &asked), Some(asked.clone()));
        assert!(cur.is_none(), "the question is cleared by the take");
        // Already answered or cancelled: nothing to take, nothing to ban.
        assert_eq!(take_matching(&mut cur, &asked), None);
        // Replaced by a question about someone else: the old click bans nobody.
        let mut cur = Some(pending(6));
        assert_eq!(take_matching(&mut cur, &asked), None);
        assert_eq!(cur, Some(pending(6)), "the new question is left alone");
    }

    fn room_with_newcomer() -> crate::room_data::RoomData {
        let owner = key(1);
        let mut rooms = crate::room_data::Rooms {
            map: std::collections::HashMap::new(),
            current_room_key: None,
            removed_rooms: std::collections::HashSet::new(),
            notification_modes: std::collections::HashMap::new(),
            migrated_rooms: Vec::new(),
            room_order: Vec::new(),
        };
        let vk = rooms.create_new_room_with_name(owner, "R".into(), "Nick".into(), false);
        let mut room = rooms.map.remove(&vk).expect("the room");
        room.room_state.provisional.entries.push(entry(&key(5)));
        room
    }

    /// Both the menu and the panel go through this: the owner with a key is
    /// offered the ban; the same owner on a device with only the public half is not.
    #[test]
    fn the_ban_needs_a_signing_key_wherever_it_is_offered() {
        let owner_vk = key(1).verifying_key();
        let mut room = room_with_newcomer();
        let ctx = ban_context_for(&room, &owner_vk).expect("the owner with a key");
        assert!(ctx.can_ban(id(5)));
        room.self_sk = None;
        room.self_vk = Some(owner_vk);
        assert!(
            ban_context_for(&room, &owner_vk).is_none(),
            "no key to sign with"
        );
    }

    /// Neither surface builds the context itself, so neither can skip the key check.
    #[test]
    fn the_menu_and_the_panel_both_use_the_one_rule() {
        for (name, src) in [
            ("conversation.rs", include_str!("../conversation.rs")),
            ("members.rs", include_str!("../members.rs")),
        ] {
            let prod = crate::util::strip_comments(src);
            let prod = prod.split("\nmod tests").next().unwrap();
            assert!(
                prod.contains("ban_context_for("),
                "{name} must use ban_context_for"
            );
            assert!(
                !prod.contains("BanContext::new("),
                "{name} builds a BanContext itself, so it could skip the key check"
            );
        }
    }

    #[test]
    fn owner_and_a_deputy_are_offered_the_ban_on_a_newcomer() {
        let s = state();
        assert!(can(&s, 1, 5), "owner");
        assert!(can(&s, 2, 5), "deputy");
    }

    #[test]
    fn an_ordinary_member_or_a_reader_with_no_key_is_not_offered_it() {
        let s = state();
        assert!(!can(&s, 3, 5), "ordinary member");
        assert!(!can(&s, 5, 5), "a newcomer");
        assert!(ban_refusal(&s, &key(1).verifying_key(), None, id(5)).is_some());
    }

    #[test]
    fn it_is_never_offered_for_a_full_member_yourself_the_owner_or_a_stranger() {
        let s = state();
        assert!(!can(&s, 1, 4), "full member");
        assert!(!can(&s, 2, 2), "yourself");
        assert!(!can(&s, 2, 1), "the owner");
        assert!(!can(&s, 1, 9), "an author with no entry");
    }

    #[test]
    fn it_is_not_offered_again_once_the_ban_stands() {
        let mut s = state();
        let ban = build_ban(&key(1).verifying_key(), &key(1), id(5), SystemTime::now());
        s.provisional.bans.push(ban);
        assert!(!can(&s, 1, 5));
    }

    #[test]
    fn a_key_that_is_not_the_owner_or_a_deputy_record_is_not_an_issuer() {
        let s = state();
        assert!(
            BanContext::new(&s, &key(1).verifying_key(), Some(&key(7).verifying_key())).is_err()
        );
        assert!(
            BanContext::new(&s, &key(1).verifying_key(), Some(&key(3).verifying_key())).is_err()
        );
    }

    #[test]
    fn the_built_ban_verifies_under_the_contract_check_for_owner_and_deputy() {
        let owner_vk = key(1).verifying_key();
        for issuer in [1u8, 2] {
            let ban = build_ban(&owner_vk, &key(issuer), id(5), SystemTime::now());
            assert!(ban_verifies(&ban, &owner_vk, &key(issuer).verifying_key()));
            assert_eq!(ban.ban.target, id(5));
            assert_eq!(ban.ban.banned_by, id(issuer));
            assert!(
                !ban_verifies(&ban, &owner_vk, &key(3).verifying_key()),
                "another key does not verify it"
            );
        }
    }

    #[test]
    fn outcome_says_whether_the_merged_state_holds_the_ban() {
        let mut s = state();
        let ban = build_ban(&key(1).verifying_key(), &key(1), id(5), SystemTime::now());
        assert_eq!(outcome(&[], &s, &ban), BanOutcome::NotKept);
        s.provisional.bans.push(ban.clone());
        assert_eq!(outcome(&[], &s, &ban), BanOutcome::Stands);
        assert_eq!(
            outcome(std::slice::from_ref(&ban), &s, &ban),
            BanOutcome::Stands
        );
        assert!(outcome_message("N", &BanOutcome::NotKept).contains("not kept"));
        assert!(!outcome_message("N", &BanOutcome::Stands).contains("not kept"));
    }

    #[test]
    fn a_new_ban_that_pushes_an_older_one_out_says_so() {
        let owner_vk = key(1).verifying_key();
        let old = build_ban(&owner_vk, &key(2), id(6), SystemTime::now());
        let new = build_ban(&owner_vk, &key(1), id(5), SystemTime::now());
        let mut s = state();
        // After the apply the cap kept the new ban and dropped the old one.
        s.provisional.bans.push(new.clone());
        let o = outcome(&[old], &s, &new);
        assert_eq!(o, BanOutcome::StandsDroppingOthers(vec![id(6)]));
        let msg = outcome_message("N", &o);
        assert!(msg.contains("list is full"), "{msg}");
        assert!(msg.contains(&id(6).to_string()), "{msg}");
    }

    #[test]
    fn the_refusal_names_why() {
        let s = state();
        let owner = key(1).verifying_key();
        let why = |reader: u8, author: u8| {
            ban_refusal(&s, &owner, Some(&key(reader).verifying_key()), id(author))
        };
        assert_eq!(why(3, 5), Some(NOT_ISSUER));
        assert_eq!(why(1, 4), Some(NOT_A_NEWCOMER));
        assert_eq!(why(2, 2), Some(NOT_YOU));
    }

    /// The desktop footer, the mobile sheet and the sheet's action all read
    /// the one flag the conversation computes per group.
    #[test]
    fn both_menus_use_the_same_condition() {
        let src = include_str!("../conversation.rs");
        assert!(src.contains("group.can_ban_newcomer = ctx.can_ban(group.author_id)"));
        assert!(src.contains("let can_ban_newcomer = group.can_ban_newcomer;"));
        assert!(src.contains("if can_ban_newcomer {"), "desktop footer");
        assert!(
            src.contains("                            can_ban_newcomer,\n"),
            "sheet target"
        );
        assert!(src.contains("MobileAction::BanNewcomer if group.can_ban_newcomer"));
    }
}
