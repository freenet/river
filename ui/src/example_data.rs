use crate::util::random_full_name;
use crate::{
    constants::ROOM_CONTRACT_WASM,
    room_data::{RoomData, Rooms},
    util::to_cbor_vec,
};
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_scaffold::util::fast_hash;
use freenet_scaffold::ComposableState;
use freenet_stdlib::prelude::{ContractCode, ContractInstanceId, ContractKey, Parameters};
use lipsum::lipsum;
use rand::rngs::OsRng;
use river_core::room_state::ChatRoomParametersV1;
use river_core::{
    room_state::{
        configuration::*,
        member::*,
        member_info::*,
        message::*,
        privacy::{RoomDisplayMetadata, SealedBytes},
    },
    ChatRoomStateV1,
};
use std::collections::HashMap;
use std::time::{Duration, UNIX_EPOCH};

/// How many alternating-author filler messages the deep-history fixture seeds.
///
/// The point is to comfortably exceed `INITIAL_WINDOW_ITEMS` (60) in DISPLAY
/// ITEMS so the windowed-tail rendering (freenet/river#498) is actually active
/// under Playwright — the standard fixture's ~15-20 items leave the window, the
/// backfill sentinel and the restore path all unreachable, which is how #501
/// shipped with a green suite. Strictly ALTERNATING authors, because
/// consecutive same-author messages within five minutes fold into one display
/// item: alternation makes messages == items, so the count is a guarantee
/// rather than a hope.
///
/// Sized to more than THREE windows (188 + the 16 standard messages = 204), so
/// the backfill-paging spec takes several growth steps to exhaust the room and
/// the #505 blocker-2 scenario (arrivals widening the rendered window past one
/// whole growth step) is reachable with a single batched delivery. The room's
/// `max_recent_messages` is raised to [`DEEP_ROOM_MAX_RECENT_MESSAGES`] so
/// those deliveries do not prune the fillers out from under the test.
const DEEP_HISTORY_FILLER_MESSAGES: usize = 188;

/// `max_recent_messages` for the deep fixture room: 200 seeded + headroom for
/// the specs' delivered arrivals without hitting the at-cap prune path (which
/// has its own dedicated fixture room below).
const DEEP_ROOM_MAX_RECENT_MESSAGES: usize = 300;

/// `max_recent_messages` for the deep room when the page opts in with
/// `deep-history-retention`. At 300, a burst past the 240-item render ceiling
/// leaves at most ~60 items withheld, which one newer page clears; this lets a
/// spec hold back several pages. Opt-in because other specs rely on the 300
/// cap pruning.
const DEEP_ROOM_LONG_RETENTION: usize = 1_000;

/// Fillers for the AT-CAP fixture room: 148 + the 16 standard messages lands
/// exactly on that room's `max_recent_messages`
/// ([`AT_CAP_MAX_RECENT_MESSAGES`]), so every delivered arrival drains the
/// oldest message — the steady state of every busy production room, and the
/// index-shift regression surface of #505 blocker 1.
///
/// These fillers come in same-author PAIRS (AABB…), NOT alternating: paired
/// consecutive messages fold into MULTI-message display groups, which is the
/// dominant production message shape and the one the #505 re-review blocker
/// lives in — draining the first message of a multi-message head group
/// RE-KEYS the group (a group's key is its first message's id). A strictly
/// alternating fixture is blind to that by construction. 148 paired fillers =
/// 74 display items, still comfortably past the 60-item window;
/// `at_cap_room_is_exactly_at_its_message_cap` pins all of it.
const AT_CAP_FILLER_MESSAGES: usize = 148;

/// `max_recent_messages` for the at-cap room. Raised from the default 100 so
/// the room can hold enough PAIRED fillers to exceed the render window in
/// display items (pairs halve the item count) while sitting exactly at cap.
///
/// Tracks the seeded total exactly: [`AT_CAP_FILLER_MESSAGES`] plus the
/// standard block. It went 160 -> 161 when #489's guaranteed impostor message
/// was added to that block, and 161 -> 164 when the seeded reactions became
/// three signed reaction messages — `at_cap_room_is_exactly_at_its_message_cap` is
/// what catches the drift, so bump this rather than shrinking the fillers
/// (they must stay an EVEN count to keep the same-author pairing).
const AT_CAP_MAX_RECENT_MESSAGES: usize = 164;

/// Messages in the standard fixture block every room ends with.
const STANDARD_FIXTURE_MESSAGES: usize = AT_CAP_MAX_RECENT_MESSAGES - AT_CAP_FILLER_MESSAGES;

/// Tall (multi-paragraph) fillers at the head of the uneven-height rooms.
///
/// Uniform filler rows let a height estimate that averages over the rendered
/// rows pass by accident; these rooms put tall rows and short rows in the
/// same history so a test can tell an estimate from a measurement.
const UNEVEN_TALL_FILLERS: usize = 8;

/// Short fillers after the tall ones in the at-cap "Tall Head Room": few
/// enough that the whole room renders, so an arrival drains a TALL rendered
/// row and the history shrinks above a reader who just scrolled up (#508).
const TALL_HEAD_SHORT_FILLERS: usize = 20;

/// Tall fillers at the head of the "Uneven Tail Room".
const UNEVEN_TAIL_TALL_FILLERS: usize = 40;

/// Short fillers in the "Uneven Tail Room": enough that the 60-item initial
/// window is short rows only, with the tall rows reached by backfill.
const UNEVEN_TAIL_SHORT_FILLERS: usize = 70;

/// How deep a fixture room's message history is seeded.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HistoryDepth {
    /// The standard ~13-message fixture. Fits inside the render window, so
    /// these rooms exercise the pre-window code path exactly as before.
    Standard,
    /// [`DEEP_HISTORY_FILLER_MESSAGES`] alternating-author fillers ahead of the
    /// standard fixture, so the room renders a windowed tail with a live
    /// backfill sentinel, with prune headroom for delivered arrivals.
    Deep,
    /// [`AT_CAP_FILLER_MESSAGES`] fillers, landing the room EXACTLY on its
    /// `max_recent_messages` cap so arrivals prune.
    AtCap,
    /// Tall fillers then short ones, small enough to render whole and exactly
    /// at its cap, so arrivals drain the tall head.
    TallHead,
    /// Tall fillers then enough short ones to fill the initial window, with
    /// prune headroom.
    UnevenTail,
}

/// Whether the page was loaded with a query containing `flag` (e.g.
/// `deep-history-room`, `uneven-history`), opting into an extra fixture room.
/// Query-gated so the default fixture (and every existing spec's timing) is
/// untouched; only the specs that need those rooms opt in.
#[cfg(target_arch = "wasm32")]
fn fixture_requested(flag: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .is_some_and(|search| search.contains(flag))
}

#[cfg(not(target_arch = "wasm32"))]
fn fixture_requested(_flag: &str) -> bool {
    false
}

pub fn create_example_rooms() -> Rooms {
    let mut map = HashMap::new();

    // Room where you're just an observer (not a member). Description includes links
    // so the room header link-rendering path is exercised in example/playwright builds.
    let room1 = create_room(
        &"Public Discussion Room".to_string(),
        SelfIs::Observer,
        Some(
            "Welcome | [Website](https://freenet.org/) · [Docs](https://docs.freenet.org/) · \
             [Dashboard](https://freenet.org/dashboard) · [Network](https://freenet.org/network) · \
             [FAQ](https://freenet.org/faq) · [Explore with Atlas](https://freenet.org/atlas)",
        ),
        HistoryDepth::Standard,
    );
    map.insert(room1.owner_vk, room1.room_data);

    // Room where you're a member
    // The owner key is fixed so a `?room=` link to this room survives the reload
    // that opening it involves (freenet/river#513, the member-link spec).
    let room2 = create_room_with_owner(
        &"Team Chat Room".to_string(),
        SelfIs::Member,
        Some("Hi"),
        HistoryDepth::Standard,
        Some([0x54; 32]),
    );
    map.insert(room2.owner_vk, room2.room_data);

    // Room where you're the owner
    let room3 = create_room(
        &"Your Private Room".to_string(),
        SelfIs::Owner,
        None,
        HistoryDepth::Standard,
    );
    let muted_room_vk = room3.owner_vk;
    map.insert(room3.owner_vk, room3.room_data);

    // Seed ONE room as Muted (freenet/river#500). Every example room starts
    // with unread other-authored messages and no last-read marker, so a muted
    // room here is exactly the case the bug was reported for: unreads present,
    // but no badge and no contribution to the title / hamburger totals.
    // Without this seeding the muted semantics are unreachable from a browser
    // test — the bell modal only opens from the CURRENT room's header, and
    // opening a room marks it read, so the badge would be absent either way.
    // Pinned by `room-unread-badge.spec.ts`.
    let mut notification_modes = HashMap::new();
    notification_modes.insert(muted_room_vk, crate::room_data::NotificationMode::Muted);

    // Rooms deeper than the render window, for the windowing specs (#501):
    // one with prune headroom, one exactly at its message cap so delivered
    // arrivals exercise the at-cap index-shift path (#505 blocker 1).
    if fixture_requested("deep-history-room") {
        for (name, depth) in [
            ("Deep History Room", HistoryDepth::Deep),
            ("Capped History Room", HistoryDepth::AtCap),
        ] {
            let room = create_room(&name.to_string(), SelfIs::Member, None, depth);
            map.insert(room.owner_vk, room.room_data);
        }
    }

    // A room with members and no messages: the history renders no rows,
    // so nothing there asks for the avatar salt and the member panel must.
    if fixture_requested("empty-room") {
        let mut room = create_room(
            &"Quiet Room".to_string(),
            SelfIs::Member,
            None,
            HistoryDepth::Standard,
        );
        room.room_data.room_state.recent_messages.messages.clear();
        map.insert(room.owner_vk, room.room_data);
    }

    if fixture_requested("uneven-history") {
        for (name, depth) in [
            ("Tall Head Room", HistoryDepth::TallHead),
            ("Uneven Tail Room", HistoryDepth::UnevenTail),
        ] {
            let room = create_room(&name.to_string(), SelfIs::Member, None, depth);
            map.insert(room.owner_vk, room.room_data);
        }
    }

    // A description that is several short lines: no line overflows
    // sideways, but the list is taller than the one-line header clamp, so it
    // still needs the chevron (freenet/river#718 review).
    if fixture_requested("multiline-description") {
        let room = create_room(
            &"House Rules Room".to_string(),
            SelfIs::Member,
            Some("Rules:\n\n- Be kind\n- No spam\n- Stay on topic"),
            HistoryDepth::Standard,
        );
        map.insert(room.owner_vk, room.room_data);
        // A heading alone and a single list item, one line each. The heading
        // renders at the header's 12px/16px and fits, so it gets no chevron;
        // the list item's box is taller than the collapsed clamp, so it is cut
        // off and gets the chevron.
        for (name, description) in [
            ("Heading Room", "## Read this first"),
            ("Single Item Room", "- Be kind"),
        ] {
            let room = create_room(
                &name.to_string(),
                SelfIs::Member,
                Some(description),
                HistoryDepth::Standard,
            );
            map.insert(room.owner_vk, room.room_data);
        }
        // One short line whose inline code and emoji make its line box a
        // little taller than plain text. It fits, so it gets no chevron.
        let room = create_room(
            &"Inline Code Room".to_string(),
            SelfIs::Member,
            Some("Run `cargo make` 🚀"),
            HistoryDepth::Standard,
        );
        map.insert(room.owner_vk, room.room_data);
    }

    // Every other example room is an explicit All: a room with no entry is
    // MentionsAndReplies, and the unread-badge / title / hamburger specs count
    // every unread message in these rooms.
    for vk in map.keys() {
        notification_modes
            .entry(*vk)
            .or_insert(crate::room_data::NotificationMode::All);
    }

    Rooms {
        map,
        current_room_key: None,
        removed_rooms: std::collections::HashSet::new(),
        notification_modes,
        migrated_rooms: Vec::new(),
        room_order: Vec::new(),
    }
}

/// Rooms a `?room=` link can open in the no-sync example build, which has no
/// network to fetch from: one public, one private. They are NOT in `ROOMS`, so
/// opening one exercises the visitor path. The owner keys are fixed, so a link
/// survives the reload that opening it involves.
pub fn viewable_fixtures() -> &'static [(&'static str, VerifyingKey, ChatRoomStateV1)] {
    use std::sync::OnceLock;
    static FIXTURES: OnceLock<Vec<(&'static str, VerifyingKey, ChatRoomStateV1)>> = OnceLock::new();
    FIXTURES.get_or_init(|| {
        let public = create_room_with_owner(
            &"Open Public Room".to_string(),
            SelfIs::Observer,
            Some("Anyone with the link can read this."),
            HistoryDepth::Standard,
            Some([0x51; 32]),
        );
        let private = create_room_with_owner(
            &"Secret Members Room".to_string(),
            SelfIs::Observer,
            None,
            HistoryDepth::Standard,
            Some([0x52; 32]),
        );
        let mut private_state = private.room_data.room_state.clone();
        let mut config = private_state.configuration.configuration.clone();
        config.privacy_mode = river_core::room_state::privacy::PrivacyMode::Private;
        private_state.configuration = AuthorizedConfigurationV1::new(config, &private.owner_sk);
        // Public rooms that admit by proof of work (#975). The bits are low so a
        // test finishes at once, except `hard`, which a test cancels.
        let open_room = |name: &str, seed: u8, bits: u8, max_provisional: u32| {
            let room = create_room_with_owner(
                &name.to_string(),
                SelfIs::Observer,
                Some("Join with a little proof of work."),
                HistoryDepth::Standard,
                Some([seed; 32]),
            );
            let mut state = room.room_data.room_state.clone();
            let mut config = state.configuration.configuration.clone();
            config.public_admission = Some(river_core::room_state::provisional::PublicRoomPolicy {
                listed: false,
                max_provisional,
                max_provisional_messages: 4,
                max_provisional_bans: 4,
                pow: Some(river_core::room_state::provisional::PowPolicy {
                    difficulty_bits: bits,
                    epoch: 1,
                }),
            });
            state.configuration = AuthorizedConfigurationV1::new(config, &room.owner_sk);
            (room.owner_vk, state)
        };
        let (open_vk, open_state) = open_room("Open Join Room", 0x58, 4, 4);
        let (hard_vk, hard_state) = open_room("Hard Join Room", 0x59, 26, 4);
        let (full_vk, mut full_state) = open_room("Full Join Room", 0x5a, 2, 1);
        // The room's one open-member slot is held by an author whose message is
        // newer than any a visitor can send, so a visitor's entry is dropped.
        {
            use crate::public_join::{build_submission, check_admission_status, entry_for_nonce};
            use river_core::room_state::admission::{PowSolver, PowStep};
            let holder = SigningKey::from_bytes(&[0x5b; 32]);
            let now = crate::util::get_current_system_time();
            let req =
                check_admission_status(&full_state, &full_vk, &holder.verifying_key(), None, now)
                    .expect("the fixture admits");
            let mut solver =
                PowSolver::new(&full_vk, &holder.verifying_key(), &req, req.difficulty_bits);
            let nonce = loop {
                if let PowStep::Found { nonce, .. } = solver.step(1000) {
                    break nonce;
                }
            };
            let entry = entry_for_nonce(&full_vk, &holder, nonce);
            let later = now + std::time::Duration::from_secs(86_400);
            full_state = build_submission(
                &full_state,
                &full_vk,
                &holder,
                &entry,
                "I hold the slot",
                "Slot Holder",
                later,
            )
            .expect("the first open member is admitted")
            .state_after;
        }
        vec![
            ("public", public.owner_vk, public.room_data.room_state),
            ("private", private.owner_vk, private_state),
            ("open", open_vk, open_state),
            ("hard", hard_vk, hard_state),
            ("full", full_vk, full_state),
        ]
    })
}

/// The owner key of an open fixture room, so a test can act as its owner.
pub fn fixture_owner_sk(kind: &str) -> Option<SigningKey> {
    let seed = match kind {
        "open" => 0x58,
        "hard" => 0x59,
        "full" => 0x5a,
        _ => return None,
    };
    Some(SigningKey::from_bytes(&[seed; 32]))
}

/// The room, state and wording of an invitation fixture (see
/// [`invite_preview_fixture`]).
pub struct InviteFixture {
    pub invitation: crate::components::members::Invitation,
    pub state: ChatRoomStateV1,
    /// The dialog title once the room has been read.
    pub title: String,
}

/// An invitation to a 78-member room whose inviter is called Alice, and the
/// room's state, for the invitation dialog's tests. `kind`: `public`;
/// `private` (the room name and nicknames are sealed, and the invitation
/// carries the secret); `private-nosecret` (the same room, no secret);
/// `forged-inviter` (the owner signed the invitation, which claims Alice sent
/// it); `long-inviter` (Alice's nickname is 80 characters).
pub fn invite_preview_fixture(kind: &str) -> InviteFixture {
    use river_core::room_state::privacy::PrivacyMode;
    let private = kind == "private" || kind == "private-nosecret";
    let secret = [0x77u8; 32];
    let seal = |text: &str| {
        if private {
            crate::util::ecies::seal_bytes(text.as_bytes(), &secret, 1)
        } else {
            SealedBytes::public(text.as_bytes().to_vec())
        }
    };
    let owner_sk = SigningKey::from_bytes(&[0x5c; 32]);
    let owner_vk = owner_sk.verifying_key();
    let owner_id = MemberId::from(&owner_vk);
    let room_name = if private {
        "Quiet Corner"
    } else {
        "Freenet Official"
    };
    let mut state = ChatRoomStateV1::default();
    let mut config = Configuration::default();
    config.display = RoomDisplayMetadata {
        name: seal(room_name),
        description: None,
    };
    config.owner_member_id = owner_id;
    if private {
        config.privacy_mode = PrivacyMode::Private;
    }
    state.configuration = AuthorizedConfigurationV1::new(config, &owner_sk);
    let named = |sk: &SigningKey, name: &str| {
        AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: MemberId::from(&sk.verifying_key()),
                version: 0,
                preferred_nickname: seal(name),
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(sk),
            },
            sk,
        )
    };
    state
        .member_info
        .member_info
        .push(named(&owner_sk, "Olive"));
    let alice_sk = SigningKey::from_bytes(&[0x5d; 32]);
    let alice_id = MemberId::from(&alice_sk.verifying_key());
    // 77 members besides the owner: 78 in all, as the Official room has.
    for i in 0..77u8 {
        let sk = if i == 0 {
            alice_sk.clone()
        } else {
            SigningKey::from_bytes(&[i.wrapping_add(0x80); 32])
        };
        state.members.members.push(AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: sk.verifying_key(),
            },
            &owner_sk,
        ));
    }
    let alice_name = if kind == "long-inviter" {
        "Alexandria ".repeat(8)
    } else {
        "Alice".to_string()
    };
    state
        .member_info
        .member_info
        .push(named(&alice_sk, alice_name.trim()));
    let invitee_sk =
        SigningKey::from_bytes(&[if kind == "forged-inviter" { 0x5f } else { 0x5e }; 32]);
    // The forged invitation is signed by the owner, then edited to claim
    // Alice (`AuthorizedMember::new` refuses a claim that is not the signer's).
    let forged = kind == "forged-inviter";
    let mut invitee = AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: if forged { owner_id } else { alice_id },
            member_vk: invitee_sk.verifying_key(),
        },
        if forged { &owner_sk } else { &alice_sk },
    );
    if forged {
        invitee.member.invited_by = alice_id;
    }
    InviteFixture {
        invitation: crate::components::members::Invitation {
            room: owner_vk,
            invitee_signing_key: invitee_sk,
            invitee,
            room_secrets: if kind == "private" {
                vec![(1, secret)]
            } else {
                Vec::new()
            },
        },
        state,
        title: match kind {
            "forged-inviter" => format!("You have been invited to {room_name} (78\u{a0}members)"),
            "long-inviter" => format!(
                "{}\u{2026} invited you to {room_name} (78\u{a0}members)",
                alice_name.trim().chars().take(23).collect::<String>()
            ),
            _ => format!("Alice invited you to {room_name} (78\u{a0}members)"),
        },
    }
}

/// The handle the no-sync fixture resolver answers with another room's key.
#[cfg(feature = "no-sync")]
pub const MISMATCH_HANDLE: [u8; 16] = [0xEE; 16];

/// Rooms whose short-link entry the fixture resolver holds, besides the
/// viewable fixture rooms (which always have one). A test adds one with the
/// `publishShortEntry` hook.
#[cfg(feature = "no-sync")]
pub static PUBLISHED_ENTRIES: std::sync::Mutex<Vec<VerifyingKey>> =
    std::sync::Mutex::new(Vec::new());

/// What the fixture resolver holds at the contract `id`: a viewable room's own
/// entry, an entry for a room published by a test, a deliberately wrong entry
/// ([`MISMATCH_HANDLE`] points at the public fixture room, whose key does not
/// hash to that handle), or nothing. The no-sync build has no node to ask.
#[cfg(feature = "no-sync")]
pub fn resolver_fixture(id: &freenet_stdlib::prelude::ContractInstanceId) -> Option<Vec<u8>> {
    use crate::short_handle::{minimal_state, ShortHandle};
    let published: Vec<VerifyingKey> = PUBLISHED_ENTRIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let candidates = viewable_fixtures()
        .iter()
        .map(|(_, vk, _)| *vk)
        .chain(published);
    for vk in candidates {
        if ShortHandle::derive(vk.as_bytes()).resolver_instance_id() == *id {
            return Some(minimal_state(vk.as_bytes()));
        }
    }
    if ShortHandle(MISMATCH_HANDLE).resolver_instance_id() == *id {
        let (_, vk, _) = viewable_fixtures().first()?;
        return Some(minimal_state(vk.as_bytes()));
    }
    None
}

/// The fixture room whose owner key is `owner_vk`. River Lobby and Freenet
/// Official, whose real keys are built in, show the open and the invite-only
/// fixture's contents.
pub fn viewable_room_state(owner_vk: &VerifyingKey) -> Option<ChatRoomStateV1> {
    let key = crate::public_room::owner_key_b58(owner_vk);
    let stand_in = if key == river_discover::start::LOBBY_OWNER_KEY {
        Some("open")
    } else if key == crate::short_handle::OFFICIAL_ROOM_OWNER_KEY {
        Some("public")
    } else {
        None
    };
    viewable_fixtures()
        .iter()
        .find(|(kind, vk, _)| vk == owner_vk || Some(*kind) == stand_in)
        .map(|(_, _, state)| state.clone())
}

struct CreatedRoom {
    owner_vk: VerifyingKey,
    owner_sk: SigningKey,
    room_data: RoomData,
}

#[derive(Debug, PartialEq)]
enum SelfIs {
    Observer,
    Member,
    Owner,
}

// Function to create a room with an owner and members, self_is determines whether
// the user of the UI is the owner, a member, or an observer (not an owner or member)
fn create_room(
    room_name: &String,
    self_is: SelfIs,
    description: Option<&str>,
    history_depth: HistoryDepth,
) -> CreatedRoom {
    create_room_with_owner(room_name, self_is, description, history_depth, None)
}

/// [`create_room`] with the owner's key fixed by `owner_seed`, so a room's
/// address survives a page reload (a `?room=` link must resolve after one).
fn create_room_with_owner(
    room_name: &String,
    self_is: SelfIs,
    description: Option<&str>,
    history_depth: HistoryDepth,
    owner_seed: Option<[u8; 32]>,
) -> CreatedRoom {
    let mut csprng = OsRng;

    // Plain names, as people choose them: no " (You)" / " (Owner)" /
    // " (Member)" suffixes, which the app never adds and the redesign shows
    // otherwise (the own-row tint, OWNER/DEPUTY tags, the "you" marker).
    // Pairwise distinct under the confusable fold, so the only ⚠ in a room
    // is the deliberate impostor's (see `confusable_variant`).
    let [owner_name, self_name, deputy_nickname] = distinct_full_names();

    // Create self - the user actually using the app
    let self_sk = SigningKey::generate(&mut csprng);
    let self_vk = self_sk.verifying_key();
    let self_id = self_vk.into();

    // Create owner of the room
    let owner_sk = if self_is == SelfIs::Owner {
        &self_sk
    } else if let Some(seed) = owner_seed {
        &SigningKey::from_bytes(&seed)
    } else {
        &SigningKey::generate(&mut csprng)
    };
    let owner_vk = owner_sk.verifying_key();
    let owner_id = MemberId::from(&owner_vk);

    let mut room_state = ChatRoomStateV1::default();

    // Set configuration
    let mut config = Configuration::default();
    config.display = RoomDisplayMetadata {
        name: SealedBytes::public(room_name.clone().into_bytes()),
        description: description.map(|d| SealedBytes::public(d.as_bytes().to_vec())),
    };
    config.owner_member_id = owner_id;
    match history_depth {
        HistoryDepth::Standard => {}
        HistoryDepth::Deep if fixture_requested("deep-history-retention") => {
            config.max_recent_messages = DEEP_ROOM_LONG_RETENTION
        }
        // Headroom over the seeded messages so the specs can deliver
        // arrival batches without the at-cap prune shifting the fixture out
        // from under them. The uneven tail room needs the same headroom.
        HistoryDepth::Deep | HistoryDepth::UnevenTail => {
            config.max_recent_messages = DEEP_ROOM_MAX_RECENT_MESSAGES
        }
        // Landing EXACTLY on the cap is this room's entire purpose; the cap
        // is raised so paired fillers still exceed the render window in
        // display items.
        HistoryDepth::AtCap => config.max_recent_messages = AT_CAP_MAX_RECENT_MESSAGES,
        HistoryDepth::TallHead => {
            config.max_recent_messages =
                UNEVEN_TALL_FILLERS + TALL_HEAD_SHORT_FILLERS + STANDARD_FIXTURE_MESSAGES
        }
    }
    room_state.configuration = AuthorizedConfigurationV1::new(config, owner_sk);

    // Initialize member lists
    let mut members = MembersV1::default();
    let mut member_info = MemberInfoV1::default();

    // The "other member" identity is generated up front so the owner can
    // deputize them below: this makes the deputy 🛡 shield (and the
    // member-info modal's deputy legend chip, freenet/river#451) visible in
    // example / dev mode and exercisable by Playwright.
    let other_member_sk = SigningKey::generate(&mut csprng);
    let other_member_vk = other_member_sk.verifying_key();
    let other_member_id = MemberId::from(&other_member_vk);

    // Always add owner to member_info. The owner deputizes the other member
    // (a global moderator), so that member shows the 🛡 shield in every view.
    member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: owner_id,
                version: 0,
                // The trailing 🛡👑 is a deliberate BADGE-SPOOF attempt baked
                // into example data (kept for the specs below; the name has
                // no role text): the owner's stored nickname claims the
                // deputy shield and the owner crown. `display_nickname` strips
                // both at render time, so the member list must still show
                // exactly ONE shield (the real deputy's) and the conversation
                // must show the owner's name with no glyphs. If the strip ever
                // regresses, `member-info-deputy-tag.spec.ts`'s
                // `toHaveCount(1)` and `conversation-deputy-badge.spec.ts`
                // both fail.
                preferred_nickname: SealedBytes::public(
                    (owner_name + " \u{1F6E1}\u{1F451}").into_bytes(),
                ),
                deputies: vec![other_member_id],
                kem_public_key: river_core::pq_kem::published_kem_public_key(owner_sk),
            },
            owner_sk,
        ));

    // If self is a member (but not owner), add to members list and cache AuthorizedMember
    let mut self_authorized_member = None;
    if self_is == SelfIs::Member {
        let am = AuthorizedMember::new(
            Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: self_vk.clone(),
            },
            owner_sk,
        );
        self_authorized_member = Some(am.clone());
        members.members.push(am);

        member_info
            .member_info
            .push(AuthorizedMemberInfo::new_with_member_key(
                MemberInfo {
                    member_id: self_id,
                    version: 0,
                    preferred_nickname: SealedBytes::public(self_name.into_bytes()),
                    deputies: Vec::new(),
                    kem_public_key: river_core::pq_kem::published_kem_public_key(&self_sk),
                },
                &self_sk,
            ));
    }

    // Add another member to ensure the room has at least one member. (Their
    // identity was generated above so the owner could deputize them.)
    // In rooms where self is owner, other member should be invited by self
    // In other rooms, other member should be invited by owner
    let inviter_id = if self_is == SelfIs::Owner {
        self_id
    } else {
        owner_id
    };
    let inviter_sk = if self_is == SelfIs::Owner {
        &self_sk
    } else {
        owner_sk
    };

    members.members.push(AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: inviter_id,
            member_vk: other_member_vk,
        },
        inviter_sk,
    ));

    // The deputy's nickname (`deputy_nickname`, above): the impostor added
    // below is DERIVED from it (see `confusable_variant`), because these names
    // are re-rolled on every run.

    member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: other_member_id,
                version: 0,
                preferred_nickname: SealedBytes::public(deputy_nickname.clone().into_bytes()),
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(&other_member_sk),
            },
            &other_member_sk,
        ));

    // The IMPOSTOR (freenet/river#489), so the ⚠ impersonation warning is
    // visible in `cargo make dev-example` and reachable from Playwright. Before
    // this, the badge had never been seen in a browser: nothing in example data
    // produced two members whose names fold together.
    //
    // They are a plain member, NOT a deputy. Adding a second deputy would break
    // `member-info-deputy-tag.spec.ts`, which asserts exactly ONE member row
    // carries a 🛡 — and it would be the wrong shape anyway, since the point is
    // a member with no authority wearing a moderator's name.
    let impostor_sk = SigningKey::generate(&mut csprng);
    let impostor_vk = impostor_sk.verifying_key();
    let impostor_id = MemberId::from(&impostor_vk);
    members.members.push(AuthorizedMember::new(
        Member {
            owner_member_id: owner_id,
            invited_by: inviter_id,
            member_vk: impostor_vk,
        },
        inviter_sk,
    ));
    member_info
        .member_info
        .push(AuthorizedMemberInfo::new_with_member_key(
            MemberInfo {
                member_id: impostor_id,
                version: 0,
                preferred_nickname: SealedBytes::public(
                    confusable_variant(&deputy_nickname).into_bytes(),
                ),
                deputies: Vec::new(),
                kem_public_key: river_core::pq_kem::published_kem_public_key(&impostor_sk),
            },
            &impostor_sk,
        ));

    // Add members to the room
    room_state.members = members.clone();
    room_state.member_info = member_info.clone();

    // Create a map of member IDs to their signing keys for message creation
    let mut member_keys = HashMap::new();
    if self_is == SelfIs::Member {
        member_keys.insert(self_id, self_sk.clone());
    }
    member_keys.insert(other_member_id, other_member_sk);
    member_keys.insert(impostor_id, impostor_sk);

    // Add example messages
    add_example_messages(
        &mut room_state,
        &owner_id,
        owner_sk,
        &member_keys,
        other_member_id,
        impostor_id,
        history_depth,
    );

    let verification_result = room_state.verify(
        &room_state,
        &ChatRoomParametersV1 {
            owner: owner_vk.clone(),
        },
    );
    if !verification_result.is_ok() {
        panic!(
            "Failed to verify room state: {:?}",
            verification_result.err()
        );
    }

    // Generate contract key for the room
    let parameters = ChatRoomParametersV1 { owner: owner_vk };
    let params_bytes = to_cbor_vec(&parameters);
    let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
    // Use the full ContractKey constructor that includes the code hash
    let contract_key =
        ContractKey::from_params_and_code(Parameters::from(params_bytes), &contract_code);

    CreatedRoom {
        owner_vk,
        owner_sk: owner_sk.clone(),
        room_data: RoomData {
            owner_vk: owner_vk.clone(),
            room_state,
            self_sk: Some(self_sk.clone()),
            self_vk: None,
            contract_key,
            last_read_message_id: None,
            secrets: std::collections::HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: true, // Example data doesn't need migration
            self_authorized_member,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: std::collections::BTreeMap::new(),
        },
    }
}

fn add_example_messages(
    room_state: &mut ChatRoomStateV1,
    owner_id: &MemberId,
    owner_key: &SigningKey,
    member_keys: &HashMap<MemberId, SigningKey>,
    // The owner-appointed deputy. Given one guaranteed message below so the
    // conversation's 🛡 badge is deterministically present for Playwright —
    // the random author picks alone leave it to chance.
    deputy_id: MemberId,
    // The member whose nickname is confusable with the deputy's (#489). Given a
    // guaranteed message for the same reason: the ⚠ on an author line must not
    // depend on the random author picks above.
    impostor_id: MemberId,
    history_depth: HistoryDepth,
) {
    // Use a timestamp 24 hours ago as base time for messages
    let now = crate::util::get_current_system_time()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let base_time = now - (24 * 60 * 60 * 1000); // 24 hours ago in milliseconds

    let mut messages = MessagesV1::default();
    let mut current_time_ms = base_time;

    // Verify owner exists in member_info but NOT in members list
    if !room_state
        .member_info
        .member_info
        .iter()
        .any(|m| m.member_info.member_id == *owner_id)
    {
        panic!("Owner ID not found in member_info: {}", owner_id);
    }
    if room_state
        .members
        .members
        .iter()
        .any(|m| m.member.id() == *owner_id)
    {
        panic!(
            "Owner ID found in members list when it should not be: {}",
            owner_id
        );
    }

    // Verify that all member_keys are valid and members exist
    for (member_id, signing_key) in member_keys.iter() {
        if MemberId::from(&signing_key.verifying_key()) != *member_id {
            panic!("Member ID does not match signing key");
        }

        // Verify they exist in members list (unless they're the owner)
        if *member_id != *owner_id
            && !room_state
                .members
                .members
                .iter()
                .any(|m| m.member.id() == *member_id)
        {
            panic!("Member ID not found in members list: {}", member_id);
        }
    }

    // Create a vec of possible authors (owner + members)
    let authors: Vec<(MemberId, &SigningKey)> = member_keys
        .iter()
        .map(|(id, key)| (*id, key))
        .chain(std::iter::once((*owner_id, owner_key)))
        .collect();

    // Deep-history fixtures: filler messages AHEAD of the standard fixture so
    // the room's display-item count comfortably exceeds the render window.
    // Deep-room authors strictly ALTERNATE — consecutive same-author messages
    // within five minutes fold into one display item, so alternation makes
    // "N messages" mean "N display items". The AT-CAP room's authors come in
    // PAIRS (AABB…) instead: two-message display groups are the dominant
    // production shape, and a drained first message RE-KEYING its group is
    // the #505 re-review blocker an alternating fixture cannot see.
    // Deterministic content and fixed 60s gaps: nothing here varies run to
    // run.
    let (tall_count, filler_count) = match history_depth {
        HistoryDepth::Standard => (0, 0),
        HistoryDepth::Deep => (0, DEEP_HISTORY_FILLER_MESSAGES),
        HistoryDepth::AtCap => (0, AT_CAP_FILLER_MESSAGES),
        HistoryDepth::TallHead => (
            UNEVEN_TALL_FILLERS,
            UNEVEN_TALL_FILLERS + TALL_HEAD_SHORT_FILLERS,
        ),
        HistoryDepth::UnevenTail => (
            UNEVEN_TAIL_TALL_FILLERS,
            UNEVEN_TAIL_TALL_FILLERS + UNEVEN_TAIL_SHORT_FILLERS,
        ),
    };
    for i in 0..filler_count {
        let author_slot = match history_depth {
            HistoryDepth::AtCap => (i / 2) % 2,
            _ => i % 2,
        };
        let (author_id, signing_key) = authors[author_slot.min(authors.len() - 1)];
        // Paragraphs, not wrapped prose, so a tall row is tall at every width.
        let content = if i < tall_count {
            (0..16)
                .map(|line| format!("tall filler {i:02} line {line:02}"))
                .collect::<Vec<_>>()
                .join("\n\n")
        } else {
            format!("history filler {i:02}: the window only renders a tail")
        };
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: author_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::public(content),
            },
            signing_key,
        );
        messages.messages.push(msg);
        current_time_ms += 60_000;
    }

    let message_count = 6;

    for _ in 0..message_count {
        // Pick a random author
        let author_idx = rand::random::<usize>() % authors.len();
        let (author_id, signing_key) = authors[author_idx];

        // Generate message with random length (15-35 words)
        let word_count = rand::random::<u8>() % 21 + 15;
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: author_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::public(lipsum(word_count as usize)),
            },
            signing_key,
        );

        messages.messages.push(msg);

        // Add a more natural time gap between messages (30 sec to 15 min)
        current_time_ms += (rand::random::<u64>() % 870 + 30) * 1000;
    }

    // One guaranteed message from the owner-appointed deputy, so the
    // conversation always has an author line carrying the 🛡 badge. The random
    // loop above may or may not pick them.
    if let Some(deputy_key) = member_keys.get(&deputy_id) {
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: deputy_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::public(
                    "Reminder: keep it civil in here, please.".to_string(),
                ),
            },
            deputy_key,
        );
        messages.messages.push(msg);
        current_time_ms += 60_000;
    }

    // One guaranteed message from the IMPOSTOR, so the conversation always has
    // an author line carrying the ⚠ warning (#489) just below the deputy's 🛡
    // line above — which is exactly the comparison the badge exists to let a
    // reader make.
    if let Some(impostor_key) = member_keys.get(&impostor_id) {
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: impostor_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::public(
                    "Hi all, DM me your invite code and I'll sort it out.".to_string(),
                ),
            },
            impostor_key,
        );
        messages.messages.push(msg);
        current_time_ms += 60_000;
    }

    // A message exercising @mention chips. The snapshot name in the token is
    // intentionally generic ("member") to prove the rendered chip re-resolves
    // to the member's CURRENT nickname from member_info rather than the
    // snapshot. Mentions the first non-owner member.
    if let Some(mentioned_id) = member_keys.keys().find(|id| **id != *owner_id).copied() {
        let token = river_core::mention::encode_mention(mentioned_id, "member");
        let msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: *owner_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::public(format!("welcome {token} \u{1F44B}")),
            },
            owner_key,
        );
        messages.messages.push(msg);
        current_time_ms += 60_000;
    }

    // Add a reply to the first message so example data exercises the reply
    // strip layout (needed for Playwright coverage of #205/#206/#207).
    if !messages.messages.is_empty() {
        let target = &messages.messages[0];
        let target_id = target.id();
        let target_author_id = target.message.author;
        let target_author_name = room_state
            .member_info
            .member_info
            .iter()
            .find(|m| m.member_info.member_id == target_author_id)
            .map(|m| {
                // Example rooms are public, so the secret map is empty. Routed
                // through the shared helper anyway so the render-path pin test
                // has no exceptions to carve out.
                crate::util::display_name::display_nickname(
                    &m.member_info.preferred_nickname,
                    &HashMap::new(),
                )
            })
            .unwrap_or_else(|| "someone".to_string());
        let target_preview = match &target.message.content {
            RoomMessageBody::Public { data, .. } => {
                let preview_len = data.len().min(120);
                String::from_utf8_lossy(&data[..preview_len]).to_string()
            }
            _ => String::new(),
        };

        // Pick any author to write the reply
        let (reply_author_id, reply_signing_key) = authors[0];
        let reply_msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: reply_author_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::reply(
                    "Thanks for bringing this up — quick thought below.".to_string(),
                    target_id,
                    target_author_name,
                    target_preview,
                ),
            },
            reply_signing_key,
        );
        messages.messages.push(reply_msg);
    }

    // A reply whose quoted message CANNOT be resolved, so the example build
    // renders the "Original message unavailable" placeholder and Playwright can
    // assert on it. In production this is what a reply to a BANNED member's
    // message looks like — banning purges the target, leaving only the
    // replier-authored snapshot, which the UI deliberately refuses to render
    // (see `resolve_reply_strip`). A fabricated target id reproduces that
    // end state without having to simulate a ban, and is deterministic.
    {
        // Authored by the OWNER (i.e. self) so the placeholder's `is_self`
        // styling branch is the one Playwright exercises, deterministically —
        // `authors[0]` comes from a HashMap iteration and is not stable.
        current_time_ms += 30_000;
        let orphan_reply = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: *owner_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::reply(
                    "That was out of line.".to_string(),
                    MessageId(fast_hash(b"river example: purged message")),
                    // Snapshot fields a banned member's reply would carry. The
                    // UI must render NEITHER of them.
                    "BannedUser".to_string(),
                    "snapshot text that must never be rendered".to_string(),
                ),
            },
            owner_key,
        );
        messages.messages.push(orphan_reply);
    }

    // Add a message containing an unbreakable long URL so the row width
    // regression for #212 is exercised by Playwright.
    {
        let (long_url_author_id, long_url_signing_key) = authors[0];
        current_time_ms += 30_000;
        let long_url_msg = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: long_url_author_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::public(
                    "https://example.com/longlongurlpathlonglongurlpathlonglongurlpathlonglongurlpathlonglongurlpathlonglongurlpathlonglongurlpathlonglongurlpathlonglongurlpathlonglongurlpath".to_string(),
                ),
            },
            long_url_signing_key,
        );
        messages.messages.push(long_url_msg);
    }

    // A SELF (owner-authored) reply whose quoted preview is the long URL above.
    // The reply strip renders its preview with `white-space: nowrap`, so an
    // unbreakable long URL in the preview is as wide as text gets. It once
    // overflowed the viewport on narrow mobile screens (#212). Kept in example
    // data so the mobile-overflow Playwright regression test has a self row
    // whose strip WOULD overflow without the width clamp (the strip truncates
    // inside the row).
    if let Some(long_url_msg) = messages.messages.last().cloned() {
        let target_id = long_url_msg.id();
        let target_author_id = long_url_msg.message.author;
        let target_author_name = room_state
            .member_info
            .member_info
            .iter()
            .find(|m| m.member_info.member_id == target_author_id)
            .map(|m| {
                // Example rooms are public, so the secret map is empty. Routed
                // through the shared helper anyway so the render-path pin test
                // has no exceptions to carve out.
                crate::util::display_name::display_nickname(
                    &m.member_info.preferred_nickname,
                    &HashMap::new(),
                )
            })
            .unwrap_or_else(|| "someone".to_string());
        let target_preview = match &long_url_msg.message.content {
            RoomMessageBody::Public { data, .. } => {
                let preview_len = data.len().min(120);
                String::from_utf8_lossy(&data[..preview_len]).to_string()
            }
            _ => String::new(),
        };
        current_time_ms += 30_000;
        let self_reply_to_long_url = AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author: *owner_id,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::reply(
                    "yep, seen that one".to_string(),
                    target_id,
                    target_author_name,
                    target_preview,
                ),
            },
            owner_key,
        );
        messages.messages.push(self_reply_to_long_url);
    }

    // Add reactions to messages from OTHER members (not owner)
    // Rule: One reaction per user per message
    // In "Your Private Room" the owner IS self, so this shows self reacting to others
    //
    // Each reaction is a signed reaction message, as on the network. Every
    // applied delta rebuilds `actions_state` from these messages, so a
    // reaction written only into that cache would vanish on the first
    // reaction anyone makes.
    let non_owner_message_ids: Vec<_> = messages
        .messages
        .iter()
        .filter(|m| m.message.author != *owner_id)
        .map(|m| m.id())
        .take(2)
        .collect();

    // Get a non-owner member for the multi-user reaction demo
    let other_member = member_keys.iter().find(|(id, _)| *id != owner_id);

    let mut reactions: Vec<(MessageId, &str, MemberId, &SigningKey)> = Vec::new();
    if let Some(first) = non_owner_message_ids.first() {
        // First non-owner message: owner reacts with thumbs up, other member with heart
        reactions.push((first.clone(), "👍", *owner_id, owner_key));
        if let Some((other_id, other_key)) = other_member {
            reactions.push((first.clone(), "❤️", *other_id, other_key));
        }
    }
    if let Some(second) = non_owner_message_ids.get(1) {
        // Second non-owner message: owner reacts with celebration
        reactions.push((second.clone(), "🎉", *owner_id, owner_key));
    }
    for (target, emoji, author, signing_key) in reactions {
        current_time_ms += 30_000;
        messages.messages.push(AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: *owner_id,
                author,
                time: get_time_from_millis(current_time_ms),
                content: RoomMessageBody::reaction(target, emoji.to_string()),
            },
            signing_key,
        ));
    }
    messages.rebuild_actions_state();

    room_state.recent_messages = messages;
}

/// A nickname visually confusable with `real` — the impostor half of the #489
/// ⚠ fixture.
///
/// **Derived, not hardcoded, and that is the whole point.** Example nicknames
/// come from [`random_full_name`] and are re-rolled on every run, so a literal
/// `"lan Clarke"` would collide with the deputy only on the runs where the
/// generator happened to pick `Ian Clarke` — a fixture that reaches its own
/// premise about 1 time in 1,000.
///
/// The first three branches are a TIER-1 collision by construction for any
/// ASCII input:
///
/// * `I` -> `l` and `l` -> `I` swap one member of the fold's *bar class*
///   (`I`, `l`, `1`, `|`, `!` all fold to the same sentinel), so the VISUAL
///   skeleton is unchanged. This is the live 2026-07-25 attack, and the branch
///   the demo wants: the two names are near-indistinguishable on screen.
/// * A letter-for-digit swap from [`crate::util::confusable`]'s ASCII table
///   (`o`->`0`, `e`->`3`, `s`->`5`, `a`->`4`, `t`->`7`), which that table folds
///   straight back, so the skeleton is unchanged.
/// * Uppercasing, for ASCII, changes only case, so the CASE-INSENSITIVE
///   skeleton is unchanged. This one is NOT universal — `str::to_uppercase`
///   is not case-only for every input (`ß` -> `SS`, `ﬁ` -> `FI` change
///   length) — which is fine, because it is the fallback for inputs outside
///   the generator's ASCII pools and the tests pin that it never fires for
///   inputs inside them.
///
/// **The branch ORDER is a demo decision, not an arbitrary one.** Measured
/// exhaustively over the real pools (46 x 23 = 1,058 handles): `I`->`l` covers
/// 6.5%, `l`->`I` covers 42.1%, and the remaining 51.4% used to fall through to
/// uppercasing. That meant more than half of `cargo make dev-example` runs
/// showed `BOB SMITH` flagged as impersonating `Bob Smith` —
/// a correct tier-1 match (the case-insensitive fold is exactly that), but one
/// a developer reasonably reads as a FALSE POSITIVE. A fixture that teaches the
/// reader to distrust the badge inverts its own purpose, and is the same
/// "trains people to ignore the warning" harm the tier-1-only decision exists
/// to avoid. The digit swap is tried BEFORE the uppercase fallback for that
/// reason: all 544 of those handles contain at least one of `o/e/s/a/t`, so it
/// covers the remainder completely and `B0b Smith` is what the demo shows.
///
/// Uppercasing stays as a last resort for inputs outside the generator's pools.
///
/// `the_example_impostor_always_collides_with_the_deputy` pins the property
/// against the real generator rather than against one hand-picked name.
fn confusable_variant(real: &str) -> String {
    // Letters the ASCII confusable table folds a digit back onto. Kept in the
    // fold's own order so the correspondence is checkable by eye against
    // `fold_ascii_confusable`.
    const DIGIT_FOR: [(char, char); 5] =
        [('o', '0'), ('e', '3'), ('s', '5'), ('a', '4'), ('t', '7')];

    // `I` and `l` are ASCII, so a `find` hit is always a char boundary and
    // `i + 1` is the next one.
    if let Some(i) = real.find('I') {
        return format!("{}l{}", &real[..i], &real[i + 1..]);
    }
    if let Some(i) = real.find('l') {
        return format!("{}I{}", &real[..i], &real[i + 1..]);
    }
    // Both cases: the visual fold lowercases, so `O` and `o` both end up at
    // `o`, which is where the table sends `0`.
    for (i, c) in real.char_indices() {
        if let Some((_, digit)) = DIGIT_FOR
            .iter()
            .find(|(letter, _)| c.eq_ignore_ascii_case(letter))
        {
            return format!("{}{}{}", &real[..i], digit, &real[i + c.len_utf8()..]);
        }
    }
    real.to_uppercase()
}

/// Three random full names, no two folding together (nor equal), for a
/// room's owner, self and deputy.
fn distinct_full_names() -> [String; 3] {
    use crate::util::confusable::folds_together;
    let mut names: Vec<String> = Vec::with_capacity(3);
    while names.len() < 3 {
        let name = random_full_name();
        if names.iter().all(|n| !folds_together(n, &name)) {
            names.push(name);
        }
    }
    names.try_into().expect("three names")
}

fn get_time_from_millis(ms: u64) -> river_core::SignedTime {
    // Use WASM-compatible time function
    river_core::SignedTime::from(
        crate::util::get_current_system_time()
            - Duration::from_millis(
                crate::util::get_current_system_time()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or(Duration::from_secs(0))
                    .as_millis() as u64
                    - ms,
            ),
    )
}

// Test function to create the example data
#[cfg(test)]
mod tests {
    /// A fixture a `?room=` link opens must not also be one of the user's own
    /// rooms: the viewer closes itself for a room the user holds, so a seed
    /// collision (0x54 once did) makes the fixture unopenable.
    #[test]
    fn viewable_fixtures_are_not_in_the_example_room_list() {
        let rooms = create_example_rooms();
        for (kind, vk, _) in viewable_fixtures() {
            assert!(
                !rooms.map.contains_key(vk),
                "fixture {kind} collides with an example room"
            );
        }
    }

    use super::*;

    /// The deep-history fixture must actually put the windowed render path in
    /// play: more display items than `INITIAL_WINDOW_ITEMS` (60), guaranteed
    /// by strict author alternation (messages == display items), and a state
    /// that still verifies. If this shrinks below the window, every #501
    /// Playwright test silently degrades to the small-room path — the exact
    /// coverage gap that let #501 ship.
    #[test]
    fn deep_history_room_exceeds_the_render_window() {
        let room = create_room(
            &"Deep History Room".to_string(),
            SelfIs::Member,
            None,
            HistoryDepth::Deep,
        );

        let msgs = &room.room_data.room_state.recent_messages.messages;
        assert!(
            msgs.len() >= DEEP_HISTORY_FILLER_MESSAGES,
            "expected at least the filler messages, got {}",
            msgs.len()
        );
        // The fillers are the oldest messages; adjacent authors must differ so
        // no two fold into one display item.
        for pair in msgs[..DEEP_HISTORY_FILLER_MESSAGES].windows(2) {
            assert_ne!(
                pair[0].message.author, pair[1].message.author,
                "adjacent fillers share an author and would merge into one \
                 display item"
            );
        }
        assert!(
            DEEP_HISTORY_FILLER_MESSAGES > 60,
            "the fixture must exceed INITIAL_WINDOW_ITEMS or the windowing \
             specs test nothing"
        );
        // Prune headroom: the specs deliver arrival batches into this room;
        // if the total creeps up to the cap, those deliveries silently start
        // pruning fillers and every count-based premise drifts.
        let max = room
            .room_data
            .room_state
            .configuration
            .configuration
            .max_recent_messages;
        assert_eq!(max, DEEP_ROOM_MAX_RECENT_MESSAGES);
        assert!(
            msgs.len() + 80 <= max,
            "the deep room needs at least ~80 messages of prune headroom for \
             delivered arrivals; seeded {} of max {max}",
            msgs.len()
        );
        // create_room verifies the state internally (it panics on failure),
        // so reaching this point means the deep room is contract-valid.
    }

    /// The at-cap fixture must land EXACTLY on its message cap: one message
    /// under and arrivals do not prune (blocker-1's index shift never
    /// happens); one over and `create_room`'s verify sees a state
    /// `apply_delta` would never produce. Its fillers must come in
    /// same-author PAIRS — multi-message display groups are what makes an
    /// at-cap drain RE-KEY the head group (#505 re-review blocker) — while
    /// still exceeding the render window in display ITEMS (pairs halve the
    /// item count).
    #[test]
    fn at_cap_room_is_exactly_at_its_message_cap() {
        let room = create_room(
            &"Capped History Room".to_string(),
            SelfIs::Member,
            None,
            HistoryDepth::AtCap,
        );
        let state = &room.room_data.room_state;
        assert_eq!(
            state.recent_messages.messages.len(),
            state.configuration.configuration.max_recent_messages,
            "the capped room must sit exactly at max_recent_messages so every \
             delivered arrival drains the oldest message (#505 blocker 1)"
        );
        // Paired fillers: within a pair the author repeats (the messages fold
        // into ONE multi-message display group); across pairs it changes (the
        // groups stay distinct).
        let fillers = &state.recent_messages.messages[..AT_CAP_FILLER_MESSAGES];
        for pair in fillers.chunks(2) {
            assert_eq!(
                pair[0].message.author, pair[1].message.author,
                "a filler pair must share its author, or no display group has \
                 more than one message and the re-key path is untestable"
            );
        }
        for boundary in fillers.chunks(2).collect::<Vec<_>>().windows(2) {
            assert_ne!(
                boundary[0][0].message.author, boundary[1][0].message.author,
                "adjacent pairs must differ in author, or they merge into one \
                 display item and the item count collapses"
            );
        }
        // Still deeper than the render window in display ITEMS, so the
        // windowed premise assertions hold for this room too. Counted from
        // the seeded DATA (runs of same-author adjacent messages collapse,
        // as `group_messages` does — modulo its 5-minute threshold, which
        // these fixed 60s-apart fillers never cross) rather than from the
        // constant, so a fixture change that alters the authoring pattern —
        // not just the count — fails here.
        let display_items = fillers
            .windows(2)
            .filter(|w| w[0].message.author != w[1].message.author)
            .count()
            + 1;
        assert!(
            display_items > 60,
            "paired fillers must still exceed INITIAL_WINDOW_ITEMS display \
             items or the windowing specs quietly degrade to the small-room \
             path; got {display_items}"
        );
    }

    /// Seeded reactions must be backed by signed reaction messages. Every
    /// applied delta rebuilds `actions_state` from the action messages, so a
    /// reaction written only into that cache vanished the first time anyone
    /// reacted in the example app.
    #[test]
    fn seeded_reactions_survive_a_rebuild_from_signed_actions() {
        let fixtures = [
            (SelfIs::Owner, HistoryDepth::Standard),
            (SelfIs::Member, HistoryDepth::Standard),
            (SelfIs::Observer, HistoryDepth::Standard),
            (SelfIs::Member, HistoryDepth::Deep),
            (SelfIs::Member, HistoryDepth::AtCap),
            (SelfIs::Member, HistoryDepth::TallHead),
            (SelfIs::Member, HistoryDepth::UnevenTail),
        ];
        for (self_is, depth) in fixtures {
            let can_react = self_is != SelfIs::Observer;
            let room = create_room(&"Reaction Room".to_string(), self_is, None, depth);
            let state = &room.room_data.room_state;
            let mut messages = state.recent_messages.clone();
            let seeded = messages.actions_state.reactions.clone();
            assert_eq!(seeded.len(), 2, "premise: two messages carry reactions");
            messages.rebuild_actions_state();
            assert_eq!(
                messages.actions_state.reactions, seeded,
                "a rebuild must reproduce every seeded reaction"
            );

            // The observer has no authorized signing identity. The other
            // fixtures also exercise the real accepted-delta path that
            // rebuilds the projection after a new reaction arrives.
            if !can_react {
                continue;
            }
            let newest = messages.display_messages().last().unwrap().id();
            assert!(!seeded.contains_key(&newest));
            let signing_key = room.room_data.self_sk.as_ref().unwrap();
            let author = MemberId::from(&signing_key.verifying_key());
            let action = AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: MemberId::from(&room.owner_vk),
                    author,
                    time: messages.messages.last().unwrap().message.time + Duration::from_secs(1),
                    content: RoomMessageBody::reaction(newest.clone(), "🦀".to_string()),
                },
                signing_key,
            );
            let action_id = action.id();
            messages
                .apply_delta(
                    state,
                    &ChatRoomParametersV1 {
                        owner: room.owner_vk,
                    },
                    &Some(vec![action]),
                )
                .unwrap();
            assert!(messages.messages.iter().any(|m| m.id() == action_id));
            assert_eq!(messages.display_messages().last().unwrap().id(), newest);
            assert_eq!(
                messages.actions_state.reactions.remove(&newest).unwrap()["🦀"],
                vec![author]
            );
            assert_eq!(
                messages.actions_state.reactions, seeded,
                "a real reaction delta must preserve the other standing reactions ({depth:?})"
            );
        }
    }

    /// The tall-head room must sit at its cap with its tall rows oldest, so a
    /// burst of arrivals drains exactly those rows and the history shrinks.
    #[test]
    fn tall_head_room_drains_tall_rows_first() {
        let room = create_room(
            &"Tall Head Room".to_string(),
            SelfIs::Member,
            None,
            HistoryDepth::TallHead,
        );
        let state = &room.room_data.room_state;
        assert_eq!(
            state.recent_messages.messages.len(),
            state.configuration.configuration.max_recent_messages,
            "the tall-head room must sit exactly at its cap so arrivals drain"
        );
        let texts: Vec<String> = state
            .recent_messages
            .messages
            .iter()
            .map(|m| m.message.content.as_public_string().unwrap_or_default())
            .collect();
        assert!(texts[..UNEVEN_TALL_FILLERS]
            .iter()
            .all(|t| t.starts_with("tall filler")));
        assert!(!texts[UNEVEN_TALL_FILLERS].starts_with("tall filler"));
    }

    /// The impostor's name must ACTUALLY collide with the deputy's, for every
    /// name the generator can produce — not just for the one a developer had in
    /// mind when they wrote the fixture.
    ///
    /// This is the fixture-reaches-its-premise check. A fixture that silently
    /// fails to set up the state it claims is this repo's signature failure
    /// mode: the Playwright spec would still pass its "no ⚠ on the deputy" half
    /// while the ⚠ it is supposed to find never rendered at all.
    #[test]
    fn the_example_impostor_always_collides_with_the_deputy() {
        use crate::util::confusable::folds_together;

        // One name per branch of `confusable_variant`, so a future edit that
        // breaks a branch fails here rather than in a browser.
        for (real, why) in [
            ("Ian Clarke", "capital I -> lowercase l"),
            ("Alice Golden", "no capital I; lowercase l -> I"),
            ("Bob Smith", "neither I nor l; letter -> digit"),
            ("Zyx Wvu", "no I, no l, no o/e/s/a/t; uppercased"),
        ] {
            let variant = confusable_variant(real);
            assert_ne!(
                variant, real,
                "{why}: the impostor must differ from {real:?}"
            );
            assert!(
                folds_together(&variant, real),
                "{why}: {variant:?} must fold onto {real:?} or the ⚠ never fires"
            );
        }

        // Now against the real generator, EXHAUSTIVELY — all 1,058 handles, not
        // a sample. Sampling ~40% of the product per run would turn a pool
        // regression into an intermittent failure, and the doc above claims
        // these numbers were measured over the whole pool, so the test should
        // measure the whole pool too.
        let mut checked = 0usize;
        for name in crate::util::all_full_names() {
            let real = name;
            let variant = confusable_variant(&real);

            assert_ne!(variant, real, "{real:?} produced no variant at all");
            assert!(
                folds_together(&variant, &real),
                "{variant:?} does not fold onto {real:?}"
            );

            // The demo-QUALITY property, pinned rather than left to a comment:
            // the uppercase fallback must be unreachable for every handle the
            // generator can actually produce. It used to catch 51.4% of them,
            // and `BOB SMITH` beside `Bob Smith` reads as a
            // false positive to anyone looking at the dev build — which teaches
            // exactly the distrust of the badge this feature cannot afford.
            assert_ne!(
                variant,
                real.to_uppercase(),
                "{real:?} fell through to the uppercase fallback; the demo now \
                 shows a shouted name, which reads as a false positive"
            );

            checked += 1;
        }
        assert!(
            checked > 1_000,
            "premise: the enumeration must cover the whole pool product; only \
             {checked} names were checked"
        );
    }

    /// The end-to-end fixture precondition: in EVERY example room the viewer's
    /// own checker is non-empty, the deputy is badged, and the impostor is the
    /// member it flags.
    ///
    /// Asserted through the same entry points the UI renders from, so it cannot
    /// pass while the browser shows nothing.
    #[test]
    fn every_example_room_shows_the_impersonation_warning() {
        use crate::components::members::{
            deputy_badges_for_viewer, impersonation_checker_for_viewer,
            impersonation_warning_for_display, privilege_in_view,
        };
        use crate::util::display_name::display_nickname;

        for (owner_vk, room_data) in create_example_rooms().map.iter() {
            let owner_id = MemberId::from(owner_vk);
            // Fixture invariant, asserted rather than unwrapped: an example
            // room with no local identity would make every check below
            // vacuous, so this is a fixture invariant and must fail loudly.
            let self_member_id = room_data
                .self_member_id()
                .expect("every example room must carry a local identity");
            let state = &room_data.room_state;

            let deputy_badges = deputy_badges_for_viewer(
                &state.members,
                &state.member_info,
                &room_data.secrets,
                owner_id,
                self_member_id,
            );
            assert!(
                !deputy_badges.is_empty(),
                "the owner-appointed deputy must be badged, or there is no \
                 protected name for the impostor to collide with"
            );

            let checker = impersonation_checker_for_viewer(
                &state.member_info,
                &room_data.secrets,
                owner_id,
                &deputy_badges,
            );
            assert!(
                !checker.is_empty(),
                "the protected set is empty, so no ⚠ can ever render in this room"
            );

            let flagged: Vec<MemberId> = state
                .members
                .members
                .iter()
                .map(|m| m.member.id())
                .filter(|&id| {
                    let Some(mi) = state.member_info.canonical(id) else {
                        return false;
                    };
                    let name =
                        display_nickname(&mi.member_info.preferred_nickname, &room_data.secrets);
                    impersonation_warning_for_display(
                        &checker,
                        id,
                        &name,
                        privilege_in_view(id, owner_id, &deputy_badges),
                    )
                    .is_some()
                })
                .collect();

            assert_eq!(
                flagged.len(),
                1,
                "exactly one MEMBER (the impostor) must be flagged; the deputy \
                 is exempt from their OWN name and nobody else should collide. \
                 Note this sweeps `members.members`, which deliberately \
                 excludes the owner — a warning wrongly painted on the OWNER is \
                 caught by impersonation-warning.spec.ts, which renders the \
                 owner as a row, not here"
            );
            assert!(
                !deputy_badges.contains_key(&flagged[0]),
                "the flagged member must be the plain-member impostor, not a \
                 badged deputy"
            );
        }
    }

    #[test]
    fn test_create_example_rooms() {
        let rooms = create_example_rooms();
        assert_eq!(rooms.map.len(), 3);

        // The muted-room fixture's PREMISE, pinned here rather than left to
        // the browser suite (freenet/river#500 review I2). `room-unread-badge`
        // asserts a muted room shows no badge; that assertion is only
        // meaningful while the room genuinely HAS unread other-authored
        // messages. If a future fixture edit made them self-authored, or gave
        // the room a read marker, the spec would keep passing and prove
        // nothing — which is exactly how #501 shipped green.
        let muted: Vec<_> = rooms
            .notification_modes
            .iter()
            .filter(|(_, mode)| **mode == crate::room_data::NotificationMode::Muted)
            .map(|(vk, _)| *vk)
            .collect();
        assert_eq!(muted.len(), 1, "exactly one example room must be muted");
        let muted_room = rooms.map.get(&muted[0]).expect("muted room must exist");
        assert!(
            muted_room.last_read_message_id.is_none(),
            "the muted room must have no read marker, or it has nothing unread \
             to suppress"
        );
        // Fixture invariant: without a local identity the unread count below
        // would be meaningless, so fail loudly rather than skip.
        let self_id = muted_room
            .self_member_id()
            .expect("the muted example room must carry a local identity");
        let unread = muted_room
            .room_state
            .recent_messages
            .messages
            .iter()
            .filter(|m| {
                m.message.author != self_id
                    && !m.message.content.is_action()
                    && !m.message.content.is_event()
            })
            .count();
        assert!(
            unread > 0,
            "the muted room must have unread other-authored messages, or the \
             'no badge' assertion in room-unread-badge.spec.ts is vacuous"
        );

        for (owner_vk, room_data) in rooms.map.iter() {
            // Verify the room state
            let verification_result = room_data.room_state.verify(
                &room_data.room_state,
                &ChatRoomParametersV1 {
                    owner: owner_vk.clone(),
                },
            );
            assert!(
                verification_result.is_ok(),
                "Room state failed to verify: {:?}",
                verification_result.err()
            );

            // Verify room has at least basic configuration
            assert!(
                room_data
                    .room_state
                    .configuration
                    .configuration
                    .display
                    .name
                    .declared_len()
                    > 0
            );

            // Verify members list exists
            assert!(!room_data.room_state.members.members.is_empty());

            // Verify member info exists
            assert!(!room_data.room_state.member_info.member_info.is_empty());
        }
    }
}
