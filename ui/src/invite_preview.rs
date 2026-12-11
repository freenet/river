//! What the invitation dialog says about the room it offers: the room's name,
//! who invited the user and how many members it has.
//!
//! An invitation carries the room owner's key, which fixes the room contract,
//! so the dialog can ask the network for the room before the user accepts. It
//! uses the same lookup a `?room=` link does ([`crate::public_room`]): one
//! plain GET, not subscribed, answered through the ordinary `GetResponse` /
//! `NotFound` handlers, which offer the answer here first ([`deliver_state`],
//! [`deliver_not_found`]).
//!
//! # What this never does
//!
//! * It does not delay or gate Accept. The dialog shows a plain fallback
//!   while the lookup runs, fails or cannot read the room, and joining works
//!   the same in every case.
//! * It keeps only three derived values (name, inviter, member count). The
//!   room state itself is dropped, so nothing here can leak into `ROOMS`.
//! * It never claims an answer once the user has accepted: from then on the
//!   room is in `PENDING_INVITES`, so [`crate::public_room::is_ours`] holds and
//!   the join's own GET response goes to the join.
//! * In a private room it reads names only with the secrets the invitation
//!   itself carries. Without them the dialog shows the fallback.

use crate::util::display_name::{sanitize_display_name, UNNAMED};
use crate::util::name_collision::{member_id_text, room_names, tagged, MIN_TAG_LEN};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::ContractInstanceId;
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::PLACEHOLDER_NICKNAME;
use river_core::room_state::ChatRoomStateV1;
use std::collections::HashMap;
use std::sync::Mutex;

/// How long a lookup may go unanswered before the dialog gives up on it and
/// shows [`UNAVAILABLE_TEXT`]. A late answer still replaces that.
#[cfg_attr(feature = "no-sync", allow(dead_code))]
const LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long after the first GET a lookup with no answer sends one more.
#[cfg_attr(feature = "no-sync", allow(dead_code))]
const LOOKUP_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(7);

/// Shown while the lookup runs.
pub const LOADING_TEXT: &str = "Loading room details\u{2026}";

/// Shown when the room could not be read: no answer, not found, or a private
/// room the invitation carries no usable secret for.
pub const UNAVAILABLE_TEXT: &str =
    "Room details are not available right now. You can still accept.";

/// The title while there is nothing to name.
pub const FALLBACK_TITLE: &str = "You have been invited to a room.";

/// Said under the title in every state.
pub const VISIBILITY_NOTE: &str = "Your name will be visible to all members of this room.";

/// What the lookup has learned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview {
    Loading,
    Ready(Details),
    Unavailable,
}

/// What the dialog names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Details {
    pub room_name: String,
    /// The inviter's nickname, or a tagged placeholder when it is unknown.
    pub inviter: String,
    pub member_count: usize,
}

/// The title: names the inviter, the room and its size once known, and is a
/// plain sentence otherwise. Pure, so it is unit-tested.
pub fn title_text(preview: &Preview) -> String {
    match preview {
        Preview::Ready(d) => format!(
            "{} invited you to {} ({})",
            d.inviter,
            d.room_name,
            crate::components::viewed_room::member_count_label(d.member_count)
        ),
        Preview::Loading | Preview::Unavailable => FALLBACK_TITLE.to_string(),
    }
}

/// The line under the title: empty once the room is named.
pub fn detail_text(preview: &Preview) -> &'static str {
    match preview {
        Preview::Loading => LOADING_TEXT,
        Preview::Unavailable => UNAVAILABLE_TEXT,
        Preview::Ready(_) => "",
    }
}

/// How the inviter is shown: their nickname, with the short member-ID tag the
/// app uses for duplicate names when another member shares it; with no
/// nickname known, a placeholder carrying that tag, so two unnamed inviters
/// still read differently.
pub fn inviter_label(name: Option<&str>, id: MemberId, collision_tag: Option<&str>) -> String {
    match name {
        Some(name) => tagged(name, collision_tag),
        None => {
            let full = member_id_text(id.0 .0);
            let tag: String = full.chars().take(MIN_TAG_LEN).collect();
            tagged(PLACEHOLDER_NICKNAME, Some(&tag))
        }
    }
}

/// The room's details from its state, or `None` when the room cannot be named
/// with the secrets held (a private room the invitation carries no usable
/// secret for, or a name that is empty once sanitised).
pub fn details_from_state(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    inviter: MemberId,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<Details> {
    let raw = crate::util::ecies::unseal_bytes_with_secrets(
        &state.configuration.configuration.display.name,
        secrets,
    )
    .ok()?;
    let room_name = sanitize_display_name(&String::from_utf8_lossy(&raw));
    if room_name.is_empty() || room_name == UNNAMED {
        return None;
    }
    let names = room_names(state, owner_vk, secrets);
    let inviter_name = names
        .names()
        .find(|(id, _)| *id == inviter)
        .and_then(|(_, name)| name.map(str::to_string));
    let tags = names.tags();
    Some(Details {
        room_name,
        inviter: inviter_label(inviter_name.as_deref(), inviter, tags.get(inviter)),
        // The owner and everyone on the members list, as the room view counts.
        member_count: 1 + state.members.members.len(),
    })
}

/// The preview being shown, with the room it is about.
pub static INVITE_PREVIEW: GlobalSignal<Option<(VerifyingKey, Preview)>> = Global::new(|| None);

/// What the response handlers need, kept out of any signal so they can read it
/// from any context.
struct Active {
    owner_vk: VerifyingKey,
    id: ContractInstanceId,
    inviter: MemberId,
    secrets: HashMap<u32, [u8; 32]>,
    requested: bool,
    preview: Preview,
    /// Bumped by each lookup, so a timer left from an earlier one stops.
    generation: u64,
}

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn with_active<R>(f: impl FnOnce(&mut Active) -> R) -> Option<R> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map(f)
}

/// The preview for `owner_vk`'s dialog. Never blocks the dialog: a signal that
/// is busy reads as `Loading` and the render is asked for again.
pub fn preview_for(owner_vk: &VerifyingKey) -> Preview {
    match INVITE_PREVIEW.try_read() {
        Ok(p) => match p.as_ref() {
            Some((vk, preview)) if vk == owner_vk => preview.clone(),
            _ => Preview::Loading,
        },
        Err(_) => {
            crate::util::name_collision::render_again_after_busy_read();
            Preview::Loading
        }
    }
}

/// Record a new preview: the mirror at once, the signal in a deferred write.
fn set_preview(owner_vk: VerifyingKey, preview: Preview) {
    let applied = with_active(|a| {
        if a.owner_vk == owner_vk {
            a.preview = preview.clone();
            true
        } else {
            false
        }
    });
    if applied != Some(true) {
        return;
    }
    crate::util::defer(move || {
        let still_active = ACTIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|a| a.owner_vk == owner_vk);
        if still_active {
            *INVITE_PREVIEW.write() = Some((owner_vk, preview));
        }
    });
}

/// Start (once) the lookup for `inv`'s room. Called from an effect each time
/// the invitation or the connection changes, so it only acts on what is new:
/// a new room resets the preview, and the GET goes out once `can_send`.
pub fn ensure(inv: &crate::components::members::Invitation, can_send: bool) {
    let owner_vk = inv.room;
    let id = *crate::util::owner_vk_to_contract_key(&owner_vk).id();
    let is_new = ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_none_or(|a| a.owner_vk != owner_vk);
    if is_new {
        let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Active {
            owner_vk,
            id,
            inviter: inv.invitee.member.invited_by,
            secrets: inv.room_secrets.iter().copied().collect(),
            requested: false,
            preview: Preview::Loading,
            generation,
        });
        crate::util::defer(move || {
            *INVITE_PREVIEW.write() = Some((owner_vk, Preview::Loading));
        });
    }
    // A room the user is in, or is joining, needs no lookup.
    if !can_send || crate::public_room::is_ours(&owner_vk, &id) {
        return;
    }
    let generation = with_active(|a| {
        if a.requested {
            None
        } else {
            a.requested = true;
            Some(a.generation)
        }
    })
    .flatten();
    if let Some(generation) = generation {
        request(owner_vk, generation);
    }
}

/// Send the GET, once more after [`LOOKUP_RETRY_AFTER`] if nothing has
/// answered, and give up after [`LOOKUP_TIMEOUT`]. The no-sync build has no
/// network: its tests answer through [`deliver_state`].
#[cfg(not(feature = "no-sync"))]
fn request(owner_vk: VerifyingKey, generation: u64) {
    crate::util::safe_spawn_local(async move {
        crate::public_room::send_lookup_get(owner_vk);
        crate::util::sleep(LOOKUP_RETRY_AFTER).await;
        if is_loading(&owner_vk, generation) {
            crate::public_room::send_lookup_get(owner_vk);
        }
        crate::util::sleep(LOOKUP_TIMEOUT - LOOKUP_RETRY_AFTER).await;
        expire_if_loading(&owner_vk, generation);
    });
}

#[cfg(feature = "no-sync")]
fn request(_owner_vk: VerifyingKey, _generation: u64) {}

#[cfg_attr(feature = "no-sync", allow(dead_code))]
fn is_loading(owner_vk: &VerifyingKey, generation: u64) -> bool {
    with_active(|a| {
        a.owner_vk == *owner_vk && a.generation == generation && a.preview == Preview::Loading
    })
    .unwrap_or(false)
}

/// Give up on a lookup still waiting: the dialog then shows
/// [`UNAVAILABLE_TEXT`]. `true` if it was still waiting.
pub fn expire_if_loading(owner_vk: &VerifyingKey, generation: u64) -> bool {
    let waiting = is_loading(owner_vk, generation);
    if waiting {
        set_preview(*owner_vk, Preview::Unavailable);
    }
    waiting
}

/// Test hook support: give up on the current lookup now.
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
pub fn expire_current_for_test() -> bool {
    let current = with_active(|a| (a.owner_vk, a.generation));
    current.is_some_and(|(vk, generation)| expire_if_loading(&vk, generation))
}

/// The dialog closed or moved to another invitation: forget the lookup.
pub fn end() {
    let had = ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .is_some();
    if had {
        crate::util::defer(|| {
            *INVITE_PREVIEW.write() = None;
        });
    }
}

/// The lookup this answer belongs to, if it is the dialog's: asked for, for
/// this contract, still without a good answer, and not a room the user is in
/// or joining.
fn claimed_by(id: &ContractInstanceId) -> Option<(VerifyingKey, MemberId, HashMap<u32, [u8; 32]>)> {
    let snapshot = waiting_lookup(id)?;
    (!crate::public_room::is_ours(&snapshot.0, id)).then_some(snapshot)
}

/// The lookup waiting for an answer about `id`: asked for, for this contract,
/// and still without a good answer. Split from [`claimed_by`] so it is tested
/// without the signals.
fn waiting_lookup(
    id: &ContractInstanceId,
) -> Option<(VerifyingKey, MemberId, HashMap<u32, [u8; 32]>)> {
    let guard = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let a = guard.as_ref()?;
    (a.id == *id && a.requested && !matches!(a.preview, Preview::Ready(_)))
        .then(|| (a.owner_vk, a.inviter, a.secrets.clone()))
}

/// Route a GET response. `true` if it was the dialog's lookup, which the
/// caller must then not treat as one of the user's rooms.
pub fn deliver_state(id: &ContractInstanceId, bytes: &[u8]) -> bool {
    let Some((owner_vk, inviter, secrets)) = claimed_by(id) else {
        return false;
    };
    let preview = crate::util::try_from_cbor_slice::<ChatRoomStateV1>(bytes)
        .and_then(|state| details_from_state(&state, &owner_vk, inviter, &secrets))
        .map_or(Preview::Unavailable, Preview::Ready);
    set_preview(owner_vk, preview);
    true
}

/// Route a `NotFound`. `true` if it was the dialog's lookup.
pub fn deliver_not_found(id: &ContractInstanceId) -> bool {
    let Some((owner_vk, _, _)) = claimed_by(id) else {
        return false;
    };
    set_preview(owner_vk, Preview::Unavailable);
    true
}

/// Route an error the node sent. It counts when it names the dialog's
/// contract while the lookup is waiting.
pub fn deliver_error(error_text: &str) {
    let waiting = with_active(|a| {
        (a.requested && a.preview == Preview::Loading && error_text.contains(&a.id.to_string()))
            .then_some((a.owner_vk, a.id))
    })
    .flatten();
    if let Some((owner_vk, id)) = waiting {
        if !crate::public_room::is_ours(&owner_vk, &id) {
            set_preview(owner_vk, Preview::Unavailable);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{AuthorizedMember, Member};
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use river_core::room_state::privacy::{RoomDisplayMetadata, SealedBytes};

    fn ready() -> Preview {
        Preview::Ready(Details {
            room_name: "Freenet Official".into(),
            inviter: "Alice".into(),
            member_count: 78,
        })
    }

    #[test]
    fn the_title_names_inviter_room_and_size() {
        assert_eq!(
            title_text(&ready()),
            "Alice invited you to Freenet Official (78 members)"
        );
        let one = Preview::Ready(Details {
            room_name: "Tiny".into(),
            inviter: "Bo".into(),
            member_count: 1,
        });
        assert_eq!(title_text(&one), "Bo invited you to Tiny (1 member)");
    }

    #[test]
    fn without_details_the_title_is_a_plain_sentence_and_the_line_says_why() {
        for p in [Preview::Loading, Preview::Unavailable] {
            assert_eq!(title_text(&p), FALLBACK_TITLE);
        }
        assert_eq!(detail_text(&Preview::Loading), LOADING_TEXT);
        assert_eq!(detail_text(&Preview::Unavailable), UNAVAILABLE_TEXT);
        assert_eq!(detail_text(&ready()), "");
    }

    #[test]
    fn the_fallback_texts_use_no_em_dash() {
        for t in [
            LOADING_TEXT,
            UNAVAILABLE_TEXT,
            FALLBACK_TITLE,
            VISIBILITY_NOTE,
        ] {
            assert!(!t.contains('\u{2014}'), "{t}");
        }
    }

    #[test]
    fn an_unnamed_inviter_is_shown_by_the_member_id_tag() {
        let id = MemberId::from(&SigningKey::from_bytes(&[3; 32]).verifying_key());
        let label = inviter_label(None, id, None);
        let tag: String = member_id_text(id.0 .0).chars().take(MIN_TAG_LEN).collect();
        assert_eq!(label, format!("{PLACEHOLDER_NICKNAME} \u{b7} {tag}"));
        // Two unnamed inviters read differently.
        let other = MemberId::from(&SigningKey::from_bytes(&[4; 32]).verifying_key());
        assert_ne!(label, inviter_label(None, other, None));
        // A named inviter shows the name, tagged only when it collides.
        assert_eq!(inviter_label(Some("Alice"), id, None), "Alice");
        assert_eq!(
            inviter_label(Some("Alice"), id, Some("AB12")),
            "Alice \u{b7} AB12"
        );
    }

    struct Room {
        owner_sk: SigningKey,
        owner_vk: VerifyingKey,
        state: ChatRoomStateV1,
    }

    fn nick(sk: &SigningKey, name: SealedBytes) -> AuthorizedMemberInfo {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version: 0,
                preferred_nickname: name,
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(sk),
            },
            sk,
        )
    }

    /// A room with an owner, `members` plain members (the first is named
    /// `inviter_name` when given), sealed by `seal`.
    fn room(
        room_name: &str,
        members: usize,
        inviter_name: Option<&str>,
        seal: &dyn Fn(&str) -> SealedBytes,
    ) -> (Room, SigningKey) {
        let owner_sk = SigningKey::from_bytes(&[0x61; 32]);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let mut state = ChatRoomStateV1::default();
        let mut config = Configuration::default();
        config.display = RoomDisplayMetadata {
            name: seal(room_name),
            description: None,
        };
        config.owner_member_id = owner_id;
        state.configuration = AuthorizedConfigurationV1::new(config, &owner_sk);
        let mut first = None;
        for i in 0..members {
            let sk = SigningKey::from_bytes(&[i as u8 + 1; 32]);
            state.members.members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: sk.verifying_key(),
                },
                &owner_sk,
            ));
            if i == 0 {
                if let Some(name) = inviter_name {
                    state.member_info.member_info.push(nick(&sk, seal(name)));
                }
                first = Some(sk);
            }
        }
        (
            Room {
                owner_sk,
                owner_vk,
                state,
            },
            first.expect("at least one member"),
        )
    }

    fn public(s: &str) -> SealedBytes {
        SealedBytes::public(s.as_bytes().to_vec())
    }

    #[test]
    fn a_public_room_is_named_with_its_inviter_and_size() {
        let (room, inviter) = room("Freenet Official", 4, Some("Alice"), &public);
        let inviter_id = MemberId::from(&inviter.verifying_key());
        let d = details_from_state(&room.state, &room.owner_vk, inviter_id, &HashMap::new())
            .expect("a public room is readable");
        assert_eq!(d.room_name, "Freenet Official");
        assert_eq!(d.inviter, "Alice");
        // The owner and four members.
        assert_eq!(d.member_count, 5);
        let _ = &room.owner_sk;
    }

    #[test]
    fn an_inviter_with_no_record_falls_back_to_the_tag() {
        let (room, inviter) = room("Room", 2, None, &public);
        let id = MemberId::from(&inviter.verifying_key());
        let d = details_from_state(&room.state, &room.owner_vk, id, &HashMap::new()).unwrap();
        assert_eq!(d.inviter, inviter_label(None, id, None));
        assert!(d.inviter.starts_with(PLACEHOLDER_NICKNAME));
    }

    #[test]
    fn a_room_name_with_nothing_visible_is_not_named() {
        let (room, inviter) = room("\u{200b}", 1, Some("Alice"), &public);
        let id = MemberId::from(&inviter.verifying_key());
        assert_eq!(
            details_from_state(&room.state, &room.owner_vk, id, &HashMap::new()),
            None
        );
    }

    #[test]
    fn a_private_room_is_read_only_with_the_invitations_secret() {
        let secret = [9u8; 32];
        let seal = move |s: &str| crate::util::ecies::seal_bytes(s.as_bytes(), &secret, 1);
        let (room, inviter) = room("Hidden Place", 3, Some("Alice"), &seal);
        let id = MemberId::from(&inviter.verifying_key());
        let with: HashMap<u32, [u8; 32]> = HashMap::from([(1, secret)]);
        let d = details_from_state(&room.state, &room.owner_vk, id, &with).expect("secret held");
        assert_eq!(d.room_name, "Hidden Place");
        assert_eq!(d.inviter, "Alice");
        // No secret, or one for another version, or a wrong one: the fallback.
        for secrets in [
            HashMap::new(),
            HashMap::from([(2, secret)]),
            HashMap::from([(1, [8u8; 32])]),
        ] {
            assert_eq!(
                details_from_state(&room.state, &room.owner_vk, id, &secrets),
                None,
                "{secrets:?}"
            );
        }
    }

    #[test]
    fn a_private_room_with_the_secret_but_unreadable_inviter_name_still_names_the_room() {
        let secret = [9u8; 32];
        let seal = move |s: &str| crate::util::ecies::seal_bytes(s.as_bytes(), &secret, 1);
        let (room, inviter) = room("Hidden Place", 2, None, &seal);
        let id = MemberId::from(&inviter.verifying_key());
        let with: HashMap<u32, [u8; 32]> = HashMap::from([(1, secret)]);
        let d = details_from_state(&room.state, &room.owner_vk, id, &with).unwrap();
        assert_eq!(d.room_name, "Hidden Place");
        assert!(d.inviter.starts_with(PLACEHOLDER_NICKNAME));
    }

    /// The answer is the dialog's only while the lookup is waiting. (Once the
    /// user is joining, `claimed_by` also refuses it: `is_ours`.)
    #[test]
    fn the_dialog_waits_only_its_own_waiting_lookup() {
        let owner = SigningKey::from_bytes(&[0x71; 32]).verifying_key();
        let id = *crate::util::owner_vk_to_contract_key(&owner).id();
        let other = *crate::util::owner_vk_to_contract_key(
            &SigningKey::from_bytes(&[0x72; 32]).verifying_key(),
        )
        .id();
        let install = |requested: bool, preview: Preview| {
            *ACTIVE.lock().unwrap() = Some(Active {
                owner_vk: owner,
                id,
                inviter: MemberId::from(&owner),
                secrets: HashMap::new(),
                requested,
                preview,
                generation: 1,
            });
        };
        install(true, Preview::Loading);
        assert!(waiting_lookup(&id).is_some());
        assert!(waiting_lookup(&other).is_none(), "another contract");
        install(false, Preview::Loading);
        assert!(waiting_lookup(&id).is_none(), "nothing was asked");
        install(
            true,
            Preview::Ready(Details {
                room_name: "R".into(),
                inviter: "A".into(),
                member_count: 1,
            }),
        );
        assert!(waiting_lookup(&id).is_none(), "a good answer is kept");
        install(true, Preview::Unavailable);
        assert!(waiting_lookup(&id).is_some(), "a late answer still helps");
        *ACTIVE.lock().unwrap() = None;
    }
}
