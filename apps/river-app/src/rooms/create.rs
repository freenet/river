//! Building a new room, an invitation to a room, and what joining a room from an invitation
//! sends and stores, the way the web UI builds each. Pure: the network and the chat delegate's
//! storage are [`super::work`]'s business.
//!
//! What this mirrors in the web UI:
//! - **A new room** (`RoomData::create_new_room_with_name` in `ui/src/room_data.rs`, called
//!   from `room_list/create_room_modal.rs`): the owner key is a fresh key and is the user's
//!   own; the first configuration is signed by it, with the name sealed under a fresh secret
//!   for a private room; the owner's nickname record (version 0) is signed by it too; a
//!   private room gets secret version 0, sealed to the owner (`owner_distribution`)
//!   and signed. The room contract's key is the bundled room-contract WASM with the owner's
//!   parameters (`owner_vk_to_contract_key`), and the room reaches the network with the web
//!   UI's seed PUT (`seed_put_request` in `freenet_api/room_synchronizer.rs`): the WASM, the
//!   parameters and the normalized state, subscribing. Checked first with the room's own
//!   limits (`new_room_refusal`), as the dialog does.
//! - **An invitation** (`members/invitation_builder.rs::create_invitation`): a fresh invitee
//!   key, its membership signed by the inviting member's own key (the web UI asks the chat
//!   delegate to sign and falls back to the same key; Ed25519 is deterministic, so both give
//!   the same signature), and for a private room every secret the inviter holds, by version
//!   (`collect_invitation_secrets`). The link routes through `https://freenet.org/open#<id>/?invitation=<code>`
//!   when the web app URL carries a valid contract id and fits within `freenet.org/open`'s bounds.
//!   (`invite_member_modal.rs`).
//! - **Joining** (the pending-invite branch of `handle_get_response` in
//!   `freenet_api/response_handler/get_response.rs`): after reading the room from the network,
//!   the nickname is checked against the room's limit, sealed for a private room under the
//!   current secret (from the room, else from the invitation: `seal_invitee_nickname`) or left
//!   out when neither has it, and signed by the invitee; the invitee's membership, that record
//!   and a join event (`RoomMessageBody::join_event`) go in. The stored room keeps the
//!   invitation's credentials (`record_invite_credentials`), its invite chain, and the
//!   invitation's secrets up to the room's current version.
//!
//! Where joining differs: the web UI publishes the joined room with a whole-state PUT. This
//! app PUTs a joined room only to move it to its current contract key after a re-key
//! ([`super::rekey`]), so it sends the same additions as an UPDATE
//! delta, as riverctl's `accept_invitation_struct` (`cli/src/api.rs`) does: the membership,
//! the invite chain members the room lacks, the nickname record, the join event. Before
//! anything is sent, the delta is applied to the room as read, and a room that would not
//! admit the invitee or keep the join event (full, or the invitee banned) refuses the join,
//! as riverctl's `refuse_if_dropped` and the web UI's `RoomAtCapacity` do.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_scaffold::ComposableState;
use freenet_stdlib::prelude::{
    ContractCode, ContractContainer, ContractKey, ContractWasmAPIVersion, Parameters,
    WrappedContract, WrappedState,
};
use river_core::ecies::{encrypt_with_symmetric_key, generate_room_secret, seal_bytes};
use river_core::invitation::Invitation;
use river_core::room_state::configuration::{
    AuthorizedConfigurationV1, Configuration, new_room_refusal,
};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersDelta};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo, nickname_refusal};
use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
use river_core::room_state::privacy::{
    PrivacyMode, RoomCipherSpec, RoomDisplayMetadata, SealedBytes,
};
use river_core::room_state::secret::{AuthorizedSecretVersionRecord, SecretVersionRecordV1};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use river_core::stored_rooms::NewRoom;

use super::room::LiveRoom;

/// The room contract the web UI ships. A room's contract key is a hash of these bytes and the
/// owner's parameters, so this is the web UI's contract and key. A file read, not a crate
/// dependency: it cannot change the WASM. `apps.yml` runs when it changes.
pub(crate) const ROOM_CONTRACT_WASM: &[u8] =
    include_bytes!("../../../../ui/public/contracts/room_contract.wasm");

pub(crate) fn params_bytes(owner: &VerifyingKey) -> Vec<u8> {
    let mut out = Vec::new();
    // CBOR of a struct of one 32-byte key into a Vec does not fail.
    let _ = ciborium::ser::into_writer(&ChatRoomParametersV1 { owner: *owner }, &mut out);
    out
}

/// The room contract key of the room `owner` owns, as the web UI derives it
/// (`owner_vk_to_contract_key` in `ui/src/util.rs`).
pub fn contract_key(owner: &VerifyingKey) -> ContractKey {
    ContractKey::from_params_and_code(
        Parameters::from(params_bytes(owner)),
        ContractCode::from(ROOM_CONTRACT_WASM),
    )
}

/// A one-line name a user typed is refused if it holds characters that draw nothing or
/// reorder text, as the web UI's dialogs refuse them (`contains_hidden_chars`).
fn hidden_char_refusal(what: &str, s: &str) -> Option<String> {
    if what == "nickname" {
        // A nickname is held to the web UI's own check, with its message.
        return crate::chat::visual_fold::contains_hidden_chars(s)
            .then(|| crate::chat::visual_fold::EMOJI_REJECTION_MESSAGE.to_owned());
    }
    s.chars()
        .any(super::room::is_hidden)
        .then(|| format!("The {what} has characters that don't show. Type it again."))
}

/// Why a new room with this name and nickname can't be made, if it can't: what the web UI's
/// create dialog checks before it creates a room.
pub fn create_refusal(name: &str, nickname: &str) -> Option<String> {
    if name.trim().is_empty() {
        return Some("Give the room a name.".into());
    }
    if let Some(r) = hidden_char_refusal("room name", name) {
        return Some(r);
    }
    if let Some(r) = hidden_char_refusal("nickname", nickname) {
        return Some(r);
    }
    let params = ChatRoomParametersV1 {
        owner: SigningKey::from_bytes(&[1; 32]).verifying_key(),
    };
    new_room_refusal(&params, name, nickname)
}

/// A room made here, ready to store and to publish. No `Debug`: it holds the owner's key.
pub struct NewRoomPlan {
    pub room: NewRoom,
    /// The seed PUT's state: the room's state, normalized.
    pub state: Vec<u8>,
}

impl NewRoomPlan {
    /// The room's name, for the screen.
    pub fn name(&self) -> String {
        LiveRoom::new(super::work::stored(&self.room)).name()
    }

    /// The seed PUT (the web UI's `seed_put_request`).
    pub fn put(&self) -> freenet_stdlib::client_api::ContractRequest<'static> {
        let container = ContractContainer::from(ContractWasmAPIVersion::V1(WrappedContract::new(
            Arc::new(ContractCode::from(ROOM_CONTRACT_WASM)),
            Parameters::from(params_bytes(&self.room.owner_vk)),
        )));
        freenet_stdlib::client_api::ContractRequest::Put {
            contract: container,
            state: WrappedState::new(self.state.clone()),
            related_contracts: Default::default(),
            subscribe: true,
            blocking_subscribe: false,
        }
    }
}

/// Build a new room owned by `owner` (a fresh key), named `name`, with the owner's `nickname`.
/// The web UI's `create_new_room_with_name`.
pub fn new_room(
    owner: SigningKey,
    name: &str,
    nickname: &str,
    private: bool,
) -> Result<NewRoomPlan, String> {
    new_room_with(owner, name, nickname, private, false)
}

/// [`new_room`], and when `anyone_can_join` (a public room only, as the web UI's create dialog
/// asks it) with the web UI's default open-admission policy in the first configuration
/// ([`super::open_admission::with_admission`], as `create_new_room_with_options` does).
pub fn new_room_with(
    owner: SigningKey,
    name: &str,
    nickname: &str,
    private: bool,
    anyone_can_join: bool,
) -> Result<NewRoomPlan, String> {
    new_room_with_options(owner, name, nickname, private, anyone_can_join, false)
}

/// [`new_room_with`], and when `list_in_discover` is also set (requires
/// `anyone_can_join && !private`), marks the room's policy `listed = true` for Atlas Discover.
pub fn new_room_with_options(
    owner: SigningKey,
    name: &str,
    nickname: &str,
    private: bool,
    anyone_can_join: bool,
    list_in_discover: bool,
) -> Result<NewRoomPlan, String> {
    let (name, nickname) = (name.trim(), nickname.trim());
    if let Some(reason) = create_refusal(name, nickname) {
        return Err(reason);
    }
    let owner_vk = owner.verifying_key();
    let owner_id = MemberId::from(&owner_vk);
    let mut state = ChatRoomStateV1::default();
    let secret = private.then(generate_room_secret);
    if secret.is_some() {
        state
            .secrets
            .versions
            .push(AuthorizedSecretVersionRecord::new(
                SecretVersionRecordV1 {
                    version: 0,
                    cipher_spec: RoomCipherSpec::Aes256Gcm,
                    created_at: crate::signed_time::now().into(),
                },
                &owner,
            ));
        state.secrets.current_version = 0;
    }
    // Sealed as the web UI seals them here: under version 0, declaring the plaintext length.
    let seal = |text: &str| match &secret {
        Some(secret) => {
            let (ciphertext, nonce) = encrypt_with_symmetric_key(secret, text.as_bytes());
            SealedBytes::Private {
                ciphertext,
                nonce,
                secret_version: 0,
                declared_len_bytes: text.len() as u32,
            }
        }
        None => SealedBytes::public(text.as_bytes().to_vec()),
    };
    let config = Configuration {
        owner_member_id: owner_id,
        privacy_mode: if private {
            PrivacyMode::Private
        } else {
            PrivacyMode::Public
        },
        display: RoomDisplayMetadata {
            name: seal(name),
            description: None,
        },
        ..Configuration::default()
    };
    let mut config = super::open_admission::with_admission(config, anyone_can_join && !private);
    if list_in_discover && anyone_can_join && !private {
        super::open_admission::apply_listed(&mut config, true);
    }
    state.configuration = AuthorizedConfigurationV1::new(config, &owner);
    state
        .member_info
        .member_info
        .push(AuthorizedMemberInfo::new(
            MemberInfo {
                member_id: owner_id,
                version: 0,
                preferred_nickname: seal(nickname),
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(&owner),
            },
            &owner,
        ));
    // The owner's version-0 secret is sealed to the owner's published KEM key, which needs the
    // owner's member_info above to be in the state. No X25519-only blob is made.
    if let Some(secret) = &secret {
        let d = river_core::pq_secrets::owner_distribution(
            &owner,
            &state,
            Some((0, secret)),
            &std::collections::BTreeSet::new(),
        );
        state.secrets.member_key_wraps.extend(d.wraps);
        state.secrets.encrypted_secrets_v2.extend(d.blobs);
    }
    let params = ChatRoomParametersV1 { owner: owner_vk };
    let state = state.normalized(&params)?;
    state
        .verify(&state, &params)
        .map_err(|e| format!("The new room is not valid: {e}"))?;
    let mut put_state = Vec::new();
    ciborium::ser::into_writer(&state, &mut put_state).map_err(|e| e.to_string())?;
    Ok(NewRoomPlan {
        room: NewRoom {
            owner_vk,
            room_state: state,
            self_vk: Some(owner_vk),
            self_sk: Some(owner),
            contract_key: contract_key(&owner_vk),
            last_read_message_id: None,
            // The owner needs none of these (the web UI leaves them empty for an owner).
            self_authorized_member: None,
            invite_chain: Vec::new(),
            self_member_info: None,
            self_nickname: None,
            invitation_secrets: BTreeMap::new(),
        },
        state: put_state,
    })
}

/// Why a newcomer gets no invitation, in the web UI's words
/// (`ui/src/components/members/invitation_builder.rs`).
pub const NEWCOMER_CANNOT_INVITE: &str =
    "Newcomers can't invite people yet. Once a member sponsors you, you can.";

/// Format a shareable invitation link matching the web UI's
/// `invite_member_modal::build_invitation_url`. When `web_app` points at a
/// Freenet contract path (`/v1/contract/web/<id>/` or `/v2/contract/web/<id>/`)
/// and the resulting `https://freenet.org/open#<id>/?invitation=<code>` link
/// passes the shared `share_link::parse_share_link` validator (matching
/// `freenet.org/open` identically), returns that URL; otherwise falls back to
/// `{web_app}?invitation={code}`.
pub fn format_invitation_link(web_app: &str, code: &str) -> String {
    if let Some(contract_id) = extract_contract_id(web_app) {
        let candidate = format!("https://freenet.org/open#{contract_id}/?invitation={code}");
        if crate::chat::share_link::parse_share_link(&candidate).is_some() {
            return candidate;
        }
    }
    format!("{web_app}?invitation={code}")
}

fn extract_contract_id(web_app: &str) -> Option<&str> {
    let without_query = web_app.split(['?', '#']).next()?;
    for marker in ["/v1/contract/web/", "/v2/contract/web/"] {
        if let Some(pos) = without_query.find(marker) {
            let id = without_query[pos + marker.len()..].split('/').next()?;
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

/// An invitation to `room` from the user, and the link that carries it. `web_app` is the web
/// app's address on the user's node (`http://<authority>/v1/contract/web/<id>/`).
pub fn invitation(room: &LiveRoom, web_app: &str) -> Result<(Invitation, String), String> {
    let invitation = mint_invitation(room)?;
    let code = invitation.to_encoded_string()?;
    let link = format_invitation_link(web_app, &code);
    Ok((invitation, link))
}

/// A fresh invitation to `room` from the user, with no link: a new key for the invitee, their
/// membership signed with the user's key, and for a private room its secrets. It is a bearer
/// credential. A direct message carries it sealed ([`super::dm_invite`]).
pub fn mint_invitation(room: &LiveRoom) -> Result<Invitation, String> {
    let Some(inviter) = &room.stored.self_sk else {
        return Err(
            "This computer doesn't hold your key for this room, so it can't make an invitation."
                .into(),
        );
    };
    // A newcomer (admitted by proof of work, not yet sponsored, or pushed out since): the room
    // takes an invited member only through a chain of listed members back to the owner, so
    // their invitation would never be accepted (the web UI's `RoomData::is_self_newcomer`).
    if super::outbox::cannot_invite_as_newcomer(room) {
        return Err(NEWCOMER_CANNOT_INVITE.into());
    }
    let invitee = SigningKey::from_bytes(&rand::random::<[u8; 32]>());
    let member = Member {
        owner_member_id: MemberId::from(&room.stored.owner_vk),
        invited_by: MemberId::from(&inviter.verifying_key()),
        member_vk: invitee.verifying_key(),
    };
    Ok(Invitation {
        room: room.stored.owner_vk,
        invitee_signing_key: invitee,
        invitee: AuthorizedMember::new(member, inviter),
        room_secrets: if room.is_private() {
            room.secrets_by_version()
        } else {
            Vec::new()
        },
    })
}

/// What joining a room sends and stores. No `Debug`: it holds the invitee's key.
pub struct JoinPlan {
    pub room: NewRoom,
    /// What to send, or `None` when the room already has everything (the invitee is already a
    /// member, as when an invitation is accepted twice).
    pub delta: Option<ChatRoomStateV1Delta>,
}

impl JoinPlan {
    /// Whether the join adds the invitee to the room. False when the invitee is already a member
    /// (an invitation accepted twice, or one for a key the room holds already).
    pub fn adds_member(&self) -> bool {
        self.delta.as_ref().is_some_and(|d| d.members.is_some())
    }
}

/// Why a join can't go ahead, and whether trying the same join again later can help (a full
/// room may have room later; a nickname over the room's limit never fits).
#[derive(Debug, PartialEq, Eq)]
pub struct JoinRefusal {
    pub why: String,
    pub retry: bool,
    /// Another current member uses the nickname: the join can go on under another one.
    pub name_taken: bool,
}

impl JoinRefusal {
    fn name_taken() -> Self {
        JoinRefusal {
            why: crate::chat::name_tags::NAME_TAKEN_REFUSAL.into(),
            retry: true,
            name_taken: true,
        }
    }

    pub(crate) fn final_(why: impl Into<String>) -> Self {
        JoinRefusal {
            why: why.into(),
            retry: false,
            name_taken: false,
        }
    }

    pub(crate) fn for_now(why: impl Into<String>) -> Self {
        JoinRefusal {
            why: why.into(),
            retry: true,
            name_taken: false,
        }
    }
}

/// Why `invitation` can't be used at all: the key it gives the invitee is not the one its
/// membership names, so joining with it would add someone else. The web UI leaves this to the
/// room contract; here it is said before anything is stored. This is a consistency check on the
/// invitation's own fields, not a validity gate and not authentication: nothing here verifies the
/// inviter's signature or that the inviter is a member, and the room contract still decides.
pub fn invitation_refusal(invitation: &Invitation) -> Option<String> {
    if invitation.invitee_signing_key.verifying_key() != invitation.invitee.member.member_vk {
        return Some(
            "This invitation is damaged: the key it carries doesn't match the membership it grants."
                .into(),
        );
    }
    // The membership it grants must be in the room it names.
    if invitation.invitee.member.owner_member_id != MemberId::from(&invitation.room) {
        return Some(
            "This invitation is damaged: the membership it grants is for a different room than \
             the one it names."
                .into(),
        );
    }
    None
}

/// A room's name as the sidebar shows it ([`super::room`]'s `clean`: hidden characters dropped,
/// every whitespace character, including line and paragraph separators, one space, runs
/// collapsed), for a message or a sentence, cut at 80 characters (on a character). The owner
/// chose the name. Empty when nothing visible is left: use [`room_name_or_standin`].
pub fn plain_room_name(name: &str) -> String {
    super::room::clean(name)
        .chars()
        .take(80)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// [`plain_room_name`], or "this chat room" when nothing visible is left.
pub fn room_name_or_standin(name: &str) -> String {
    let plain = plain_room_name(name);
    if plain.is_empty() {
        "this chat room".to_owned()
    } else {
        plain
    }
}

/// The message the web UI offers to copy for an invitation (`InviteMemberBody`'s `default_msg`
/// in `invite_member_modal.rs`): the room's name, how to join, the link, and the warning that an
/// invitation is for one person. The room name is the room owner's text, so control characters
/// are dropped and a long one is cut.
pub fn invitation_message(room_name: &str, link: &str) -> String {
    let name = room_name_or_standin(room_name);
    format!(
        "You've been invited to join the chat room \"{name}\"!\n\n\
         To join:\n\
         1. Install Freenet from https://freenet.org\n\
         2. Open this link:\n\
         {link}\n\n\
         IMPORTANT: This invitation is for you only \u{2014} do not share it with anyone else. \
         It contains a unique identity key. If someone else uses this link, you will both \
         share the same identity and neither will work correctly."
    )
}

/// The room a pasted room link names: the `room=` value of a link such as
/// `https://freenet.org/open#<River>/?room=<key>` (what room details and the web UI share for
/// a public room), the same link on a node, or a bare `?room=<key>`. The value is an owner key
/// (32 bytes in base58) or a short handle (16 bytes). `None` for anything else, an invitation
/// included: a room link is not a credential. One naming the room's key is joined here
/// ([`link_join`]); a short handle is resolved via `short_resolve` before joining.
pub fn room_link_target(pasted: &str) -> Option<String> {
    let text = pasted.trim();
    if text.len() > MAX_ROOM_LINK_LEN || text.contains("invitation=") {
        return None;
    }
    let start = ["?room=", "&room="]
        .iter()
        .filter_map(|m| text.find(m).map(|i| i + m.len()))
        .min()?;
    let value: String = text[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    let rest = &text[start + value.len()..];
    if !(rest.is_empty() || rest.starts_with(['&', '#'])) {
        return None;
    }
    let bytes = bs58::decode(&value).into_vec().ok()?;
    matches!(bytes.len(), 32 | 16).then_some(value)
}

/// The room key a room link's `target` ([`room_link_target`]) names, when it is already a
/// full 32-byte verifying key rather than a 16-byte short handle.
pub fn room_link_key(target: &str) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = bs58::decode(target).into_vec().ok()?.try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

/// The longest pasted text read as a room link: a share link with a room key is under 150
/// characters.
const MAX_ROOM_LINK_LEN: usize = 1024;

/// The longest pasted invite code or link that is looked at. A real invitation is a few hundred
/// bytes, and a private room's adds about 90 characters per secret version it has had, so a room
/// that has rotated its secret 100 times needs about 9.9 KB; this leaves room for about 120.
/// It is small because base58 decoding is quadratic in the length: the cost at 64 KiB was
/// billions of steps per edit.
pub const MAX_INVITE_PASTE_LEN: usize = 12 * 1024;

/// The invitation a pasted invite code or link holds. An invitation is a bearer credential and
/// what is pasted is untrusted, so the text is bounded first, no error repeats any of it, and a
/// payload that does not decode or that contradicts itself is refused here.
pub fn decode_invitation(pasted: &str) -> Result<Invitation, String> {
    if pasted.len() > MAX_INVITE_PASTE_LEN {
        return Err(
            "That is too long to be an invite code (the limit is about 12 KB of pasted \
             text, all of it counted; a private room with a very large number of secret \
             versions may not fit)."
                .into(),
        );
    }
    let code = river_core::invitation::invitation_text_from_paste(pasted);
    if code.is_empty() {
        return Err("Paste an invite code.".into());
    }
    let invitation = Invitation::from_encoded_string(&code)
        .map_err(|_| "That doesn't look like a valid invite code.".to_owned())?;
    match invitation_refusal(&invitation) {
        Some(why) => Err(why),
        None => Ok(invitation),
    }
}

/// `nickname` cut, on a character boundary, to the longest the room takes. Only for a nickname
/// made for the user: a typed one is refused when too long, not changed. When nothing is left (the
/// first character is wider than the limit) the fixed "Member" is used if it fits, as `riverctl`
/// does; `None` when even that is over the limit.
pub fn fit_nickname(nickname: &str, config: &Configuration) -> Option<String> {
    let limit = config
        .max_nickname_size
        .min(river_core::room_state::member_info::NICKNAME_CEILING);
    let mut end = nickname.len().min(limit);
    while !nickname.is_char_boundary(end) {
        end -= 1;
    }
    let cut = nickname[..end].trim_end();
    if !cut.is_empty() {
        return Some(cut.to_owned());
    }
    (FALLBACK_NICKNAME.len() <= limit).then(|| FALLBACK_NICKNAME.to_owned())
}

/// [`fit_nickname`] for a nickname made for the user, with a number added when a member of the
/// room uses it (`taken`): the user did not choose it, so is not asked to choose another.
pub fn free_nickname(
    nickname: &str,
    config: &Configuration,
    taken: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let fitted = fit_nickname(nickname, config)?;
    if !taken(&fitted) {
        return Some(fitted);
    }
    let numbered = (2..100).find_map(|n| {
        let number = format!(" {n}");
        let shorter = Configuration {
            max_nickname_size: config
                .max_nickname_size
                .min(river_core::room_state::member_info::NICKNAME_CEILING)
                .checked_sub(number.len())?,
            ..Default::default()
        };
        let name = fit_nickname(&fitted, &shorter)? + &number;
        (!taken(&name)).then_some(name)
    });
    // Every number taken: the join says the name is.
    Some(numbered.unwrap_or(fitted))
}

/// The room `state`, as the member holding `sk` reads it before joining: whose names are in use
/// there ([`LiveRoom::nickname_refused`]).
pub(super) fn read_before_join(
    owner_vk: VerifyingKey,
    sk: &SigningKey,
    state: &ChatRoomStateV1,
    contract_key: ContractKey,
    invitation_secrets: BTreeMap<u32, [u8; 32]>,
) -> LiveRoom {
    LiveRoom::new(super::work::stored(&NewRoom {
        owner_vk,
        room_state: state.clone(),
        self_vk: Some(sk.verifying_key()),
        self_sk: Some(sk.clone()),
        contract_key,
        last_read_message_id: None,
        self_authorized_member: None,
        invite_chain: Vec::new(),
        self_member_info: None,
        self_nickname: None,
        invitation_secrets,
    }))
}

/// The invitation's secrets the room has reached (the web UI drops later ones).
pub(super) fn reached_secrets(
    invitation: &Invitation,
    state: &ChatRoomStateV1,
) -> BTreeMap<u32, [u8; 32]> {
    invitation
        .room_secrets
        .iter()
        .filter(|(v, _)| *v <= state.secrets.current_version)
        .copied()
        .collect()
}

/// The nickname used when a generated one does not fit at all.
const FALLBACK_NICKNAME: &str = "Member";

/// Why `nickname` can't be used to join, before the room is read.
pub fn join_refusal(nickname: &str) -> Option<String> {
    if nickname.trim().is_empty() {
        return Some("Choose a nickname for this room.".into());
    }
    if nickname.len() > river_core::room_state::member_info::NICKNAME_CEILING {
        return Some("That nickname is too long.".into());
    }
    hidden_char_refusal("nickname", nickname)
}

/// The room's current secret sealed to the member holding `sk`, from the room itself
/// (the web UI's `current_secret_from_state`).
fn current_secret_from_state(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    sk: &SigningKey,
) -> Option<([u8; 32], u32)> {
    let version = state.secrets.current_version;
    let secret = river_core::pq_secrets::secrets_for_member(sk, owner_vk, &state.secrets)
        .remove(&version)?;
    Some((secret, version))
}

/// Join the room `state` (as read from the network under `contract_key`) with `invitation`,
/// as `nickname`, at `now`. Only the room contract this build bundles is read and joined: a
/// room the network keeps under another generation is not found here, where the web UI would
/// look for it under older keys too.
pub fn join(
    invitation: &Invitation,
    nickname: &str,
    state: &ChatRoomStateV1,
    contract_key: ContractKey,
    now: SystemTime,
) -> Result<JoinPlan, JoinRefusal> {
    if let Some(reason) = join_refusal(nickname).or_else(|| invitation_refusal(invitation)) {
        return Err(JoinRefusal::final_(reason));
    }
    let owner_vk = invitation.room;
    let params = ChatRoomParametersV1 { owner: owner_vk };
    let owner_id = params.owner_id();
    let config = &state.configuration.configuration;
    if config.owner_member_id != owner_id {
        return Err(JoinRefusal::final_(
            "Freenet gave back a room that isn't the one this invitation is for.",
        ));
    }
    if let Some(reason) = nickname_refusal(nickname.len(), config) {
        return Err(JoinRefusal::final_(format!(
            "{reason} Join again with a shorter nickname."
        )));
    }
    let sk = &invitation.invitee_signing_key;
    let me = MemberId::from(&sk.verifying_key());
    let invitation_secrets = reached_secrets(invitation, state);
    let present: std::collections::HashSet<MemberId> = state
        .members
        .members
        .iter()
        .map(|m| m.member.id())
        .collect();
    // Already in the room (an invitation accepted twice, or one re-sent to a member): nothing
    // about the member is sent again, as the web UI's `build_state_for_put` adds nothing then.
    // A second join event or a new version-0 nickname record would only repeat or replace what
    // the room has.
    let already = me == owner_id || present.contains(&me);
    // Before anything is signed. Someone already in the room keeps the name they have there.
    if !already
        && read_before_join(
            owner_vk,
            sk,
            state,
            contract_key,
            invitation_secrets.clone(),
        )
        .nickname_refused(nickname)
    {
        return Err(JoinRefusal::name_taken());
    }
    let sealed = if already {
        None
    } else if config.privacy_mode == PrivacyMode::Private {
        current_secret_from_state(state, &owner_vk, sk)
            .or_else(|| {
                let v = state.secrets.current_version;
                invitation_secrets.get(&v).map(|s| (*s, v))
            })
            .map(|(secret, version)| seal_bytes(nickname.as_bytes(), &secret, version))
            .or_else(|| {
                // Only an older secret (an invitation minted before the latest rotation).
                // The record must go out now: it publishes the post-quantum key the owner
                // seals the current secret to. It carries the placeholder every River client
                // uses, never the chosen nickname, which members banned at that rotation could
                // read; the background record fix swaps the nickname in once the current
                // secret arrives (`outbox::own_record_fix`).
                let (version, secret) = river_core::pq_secrets::held_secrets(
                    sk,
                    &owner_vk,
                    &state.secrets,
                    &invitation_secrets,
                )
                .into_iter()
                .max_by_key(|(version, _)| *version)?;
                Some(seal_bytes(
                    river_core::room_state::member_info::PLACEHOLDER_NICKNAME.as_bytes(),
                    &secret,
                    version,
                ))
            })
    } else {
        Some(SealedBytes::public(nickname.as_bytes().to_vec()))
    };
    let member_info = sealed.map(|preferred_nickname| {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: me,
                version: 0,
                preferred_nickname,
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(sk),
            },
            sk,
        )
    });
    let invite_chain = state
        .members
        .get_invite_chain(&invitation.invitee, &params)
        .unwrap_or_default();
    let mut adding = Vec::new();
    if !already {
        if state.members.members.len() >= config.max_members {
            return Err(JoinRefusal::for_now("This room is full."));
        }
        adding.push(invitation.invitee.clone());
        // The invite chain the room lacks, only for a new member: a member already in the room
        // is not re-added at all.
        for m in &invite_chain {
            if !present.contains(&m.member.id()) {
                adding.push(m.clone());
            }
        }
    }
    // Stamped by the clock, not the send rule (`signed_time::send_time`): a membership event is
    // not a reply that can sort above its target (freenet/river#1253).
    let join_event = AuthorizedMessageV1::new(
        MessageV1 {
            room_owner: owner_id,
            author: me,
            content: RoomMessageBody::join_event(),
            time: crate::signed_time::whole_millis(now).into(),
        },
        sk,
    );
    let join_id = join_event.id();
    let delta = ChatRoomStateV1Delta {
        recent_messages: (!already).then(|| vec![join_event]),
        members: (!adding.is_empty()).then(|| MembersDelta::new(adding)),
        member_info: member_info.clone().map(|i| vec![i]),
        ..Default::default()
    };
    let delta = (delta != ChatRoomStateV1Delta::default()).then_some(delta);
    let mut joined = state.clone();
    if let Some(delta) = &delta {
        joined
            .apply_delta(&ChatRoomStateV1::default(), &params, &Some(delta.clone()))
            .map_err(|e| JoinRefusal::for_now(format!("The room won't take you: {e}")))?;
    }
    let admitted = me == owner_id || joined.members.members.iter().any(|m| m.member.id() == me);
    let kept = already
        || joined
            .recent_messages
            .messages
            .iter()
            .any(|m| m.id() == join_id);
    if !admitted || !kept {
        return Err(JoinRefusal::final_(
            "The room won't take you. You may have been banned, or the invitation may no longer \
             be valid.",
        ));
    }
    // A member already in the room keeps the nickname record the room has for them.
    let member_info = member_info.or_else(|| {
        joined
            .member_info
            .member_info
            .iter()
            .find(|i| i.member_info.member_id == me)
            .cloned()
    });
    Ok(JoinPlan {
        room: NewRoom {
            owner_vk,
            room_state: joined,
            self_vk: Some(sk.verifying_key()),
            self_sk: Some(sk.clone()),
            contract_key,
            last_read_message_id: None,
            self_authorized_member: Some(invitation.invitee.clone()),
            invite_chain,
            self_member_info: member_info,
            self_nickname: Some(nickname.to_owned()),
            invitation_secrets,
        },
        delta,
    })
}

/// Whether `state` offers to join from its link: a public room that admits by proof of work (the
/// web UI's `offers_join`). A private room, or a public one with no such policy, does not.
pub fn offers_join(state: &ChatRoomStateV1) -> bool {
    let config = &state.configuration.configuration;
    config.privacy_mode == PrivacyMode::Public
        && river_core::room_state::admission::admits_by_pow(config)
}

/// Why a room's link joins nothing: the room does not admit anyone this way, whether it never
/// did or stopped. Not the web UI's viewer notice ("You're reading this room. ..."): no room is
/// being read here, only a link that failed to join.
pub const LINK_NOT_OPEN: &str =
    "Only invited people can write here. Ask a member for an invitation.";

/// Join the open room `owner_vk` (read from the network under `contract_key` as `state`) from
/// its link, as `nickname`, with the fresh member key `sk`: the web UI's join from the room
/// viewer (`ui/src/public_join.rs`). The stored fields are the ones its `build_room_data`
/// stores: the fresh key, a public record at version 1 carrying the post-quantum key, no
/// authorized member and no invite chain. The timing differs: the web UI stores the room only after
/// the first message is posted, with the entry, record and message applied to its state; this
/// stores the state as read now, at the join, so the room is in the list before a message.
/// Nothing is sent now (`delta: None`): an entry is kept only while the room holds a message of
/// its author, so the first message carries the proof of work, the record and itself in one
/// delta, as a newcomer the room pruned rejoins ([`super::readmit`]). Until then the room holds
/// nothing of the user's, which is how the app knows the first message joins
/// ([`super::outbox::never_joined`]).
pub fn link_join(
    owner_vk: VerifyingKey,
    sk: SigningKey,
    nickname: &str,
    state: &ChatRoomStateV1,
    contract_key: ContractKey,
    now: SystemTime,
) -> Result<JoinPlan, JoinRefusal> {
    use super::readmit::Refusal;
    use river_core::room_state::admission::{
        AdmissionRequirements, AdmissionStatus, NeedsAdmissionReason, admission_status,
    };
    if let Some(reason) = join_refusal(nickname) {
        return Err(JoinRefusal::final_(reason));
    }
    let nickname = nickname.trim();
    let params = ChatRoomParametersV1 { owner: owner_vk };
    let config = &state.configuration.configuration;
    if config.owner_member_id != params.owner_id() {
        return Err(JoinRefusal::final_(
            "Freenet gave back a room that isn't the one this link is for.",
        ));
    }
    if !offers_join(state) {
        return Err(JoinRefusal::final_(LINK_NOT_OPEN));
    }
    if let Some(reason) = nickname_refusal(nickname.len(), config) {
        return Err(JoinRefusal::final_(format!(
            "{reason} Join again with a shorter nickname."
        )));
    }
    let vk = sk.verifying_key();
    match admission_status(state, &params, &vk, None, now) {
        AdmissionStatus::Banned => return Err(JoinRefusal::final_(Refusal::Banned.text())),
        AdmissionStatus::NeedsAdmission {
            reason,
            requirements,
        } => match reason {
            // Another key holds this key's member id: only with a member-id collision.
            NeedsAdmissionReason::Shadowed => {
                return Err(JoinRefusal::final_(Refusal::Shadowed.text()));
            }
            // river-core gives these only for a stored entry, and a join has none yet: a full
            // room is found when the first message is sent ([`super::readmit::decide`]).
            NeedsAdmissionReason::RoomFull
            | NeedsAdmissionReason::PolicyChanged(_)
            | NeedsAdmissionReason::Pruned => {
                debug_assert!(
                    false,
                    "admission_status gave {reason:?} with no stored entry"
                );
                return Err(JoinRefusal::final_(
                    "Something went wrong while joining. Try again.",
                ));
            }
            NeedsAdmissionReason::NeverAdmitted => {
                if !matches!(
                    requirements,
                    AdmissionRequirements::Open { pow: Some(_), .. }
                ) {
                    return Err(JoinRefusal::final_(LINK_NOT_OPEN));
                }
            }
        },
        // A fresh key is never any of these.
        AdmissionStatus::Owner | AdmissionStatus::Member | AdmissionStatus::Provisional => {
            return Err(JoinRefusal::final_(
                "Something went wrong while joining. Try again.",
            ));
        }
    }
    if read_before_join(owner_vk, &sk, state, contract_key, BTreeMap::new())
        .nickname_refused(nickname)
    {
        return Err(JoinRefusal::name_taken());
    }
    // The web UI's record: the next version for this id (1 for a new key), public, with the
    // published post-quantum key.
    let me = MemberId::from(&vk);
    let version = state
        .member_info
        .member_info
        .iter()
        .filter(|i| i.member_info.member_id == me)
        .map(|i| i.member_info.version)
        .max()
        .map_or(1, |v| v + 1);
    let mut record = MemberInfo::new_public(me, version, nickname.to_owned());
    record.kem_public_key = river_core::pq_kem::published_kem_public_key(&sk);
    let info = AuthorizedMemberInfo::new_with_member_key(record, &sk);
    Ok(JoinPlan {
        room: NewRoom {
            owner_vk,
            room_state: state.clone(),
            self_vk: Some(vk),
            self_sk: Some(sk),
            contract_key,
            last_read_message_id: None,
            self_authorized_member: None,
            invite_chain: Vec::new(),
            self_member_info: Some(info),
            self_nickname: Some(nickname.to_owned()),
            invitation_secrets: BTreeMap::new(),
        },
        delta: None,
    })
}

#[cfg(test)]
#[path = "create_tests.rs"]
mod tests;
