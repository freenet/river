//! Event selection for `message stream` / `room events` (freenet/river#1178),
//! and the room event kinds found by comparing room states: members, bans,
//! nicknames and configuration.
//!
//! The message kinds (`messages`, `reactions`, `deletes`) are tracked by the
//! stream loops in `api.rs`, which keep per-message state across polls. This
//! module decides which kinds are printed ([`EventSelection`]) and produces
//! the room kinds ([`RoomEventTracker`]).
//!
//! # Compatibility
//!
//! With no `--events` flag the selection is exactly the three message kinds
//! that existed before this module, and the output is byte-identical to
//! before. River Moderator rejects unknown event `type` values and nova
//! installs new riverctl releases automatically, so [`DEFAULT_KINDS`] must
//! never grow.
//!
//! # Which states are compared
//!
//! A stream's reads are not monotonic: a lagging replica can answer with an
//! older state, and when the current contract has no state the read recovers
//! it from an older contract generation. Diffing such a state against a newer
//! baseline reports everyone who joined since as removed, then re-adds them on
//! the next read. So the tracker compares the baseline with the MERGE of the
//! baseline and each new state. Room state is a CRDT: merging an older state
//! into a newer one changes nothing, so it produces no events, and merging a
//! newer one gives the newer one. The merge runs this riverctl's bundled
//! room-state rules (the same crate the contract is built from).
//!
//! # Adding a room event kind
//!
//! 1. Add a [`StreamEventKind`] variant (its doc line is the `--help` text).
//! 2. Add its [`RoomEvent`] variant(s), with their `kind()` and human line.
//! 3. Write a `fn(&Diff) -> Vec<RoomEvent>` and return it from
//!    [`StreamEventKind::room_diff`].
//! 4. Add its rows to the README's "Stream events" reference. The test
//!    `readme_documents_every_room_event_field` fails until they match.
//!
//! The compiler checks steps 2 and 3: `kind()`, the human line and
//! `room_diff` are exhaustive matches.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::Write;

use anyhow::Result;
use clap::ValueEnum;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::configuration::Configuration;
use river_core::room_state::member::{BanResolution, MemberId};
use river_core::room_state::member_info::MemberInfoV1;
use river_core::room_state::privacy::SealedBytes;
use river_core::room_state::provisional::AdmissionEvidence;
use river_core::room_state::ChatRoomParametersV1;
use river_core::ChatRoomStateV1;
use serde::Serialize;

use crate::deputies::display_nickname;
use crate::output::OutputFormat;

/// A kind of stream event, as named on the command line
/// (`--events members,bans`). Room kinds are printed in declaration order
/// within one update.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StreamEventKind {
    /// `message` and `edit` (default).
    Messages,
    /// `reaction` (default).
    Reactions,
    /// `delete` (default).
    Deletes,
    /// `config_changed`.
    Config,
    /// `ban_added` and `ban_removed`.
    Bans,
    /// `member_added` and `member_removed`.
    Members,
    /// `nickname_changed`.
    Nicknames,
    /// Every kind, including kinds added in later releases.
    All,
}

/// What a room kind reports between two room states.
pub type RoomDiff = fn(&Diff<'_>) -> Vec<RoomEvent>;

impl StreamEventKind {
    /// The diff that produces this kind's events, or `None` for the message
    /// kinds (tracked by the stream loops) and `All`.
    pub fn room_diff(self) -> Option<RoomDiff> {
        match self {
            Self::Messages | Self::Reactions | Self::Deletes | Self::All => None,
            Self::Config => Some(config_events),
            Self::Bans => Some(ban_events),
            Self::Members => Some(member_events),
            Self::Nicknames => Some(nickname_events),
        }
    }
}

/// What `message stream` prints with no `--events` flag. Never extend this:
/// it is the compatibility contract for existing consumers.
pub const DEFAULT_KINDS: [StreamEventKind; 3] = [
    StreamEventKind::Messages,
    StreamEventKind::Reactions,
    StreamEventKind::Deletes,
];

/// The set of event kinds a stream prints. Never contains `All`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSelection(BTreeSet<StreamEventKind>);

impl Default for EventSelection {
    fn default() -> Self {
        Self(DEFAULT_KINDS.into_iter().collect())
    }
}

impl EventSelection {
    /// The selection for an `--events` list: the default when the list is
    /// empty, every kind when it names `all`, otherwise exactly the list.
    pub fn new(requested: &[StreamEventKind]) -> Self {
        if requested.is_empty() {
            Self::default()
        } else if requested.contains(&StreamEventKind::All) {
            Self(
                StreamEventKind::value_variants()
                    .iter()
                    .copied()
                    .filter(|k| *k != StreamEventKind::All)
                    .collect(),
            )
        } else {
            Self(requested.iter().copied().collect())
        }
    }

    pub fn contains(&self, kind: StreamEventKind) -> bool {
        self.0.contains(&kind)
    }

    /// The selected room kinds' diffs, in printing order.
    fn room_diffs(&self) -> impl Iterator<Item = RoomDiff> + '_ {
        self.0.iter().filter_map(|k| k.room_diff())
    }
}

// --- the events -------------------------------------------------------------------

/// How a member joined.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JoinMethod {
    /// A member invited them.
    Invited,
    /// Admitted by proof of work in an open public room (provisional).
    ProofOfWork,
    /// A provisional member became a full member.
    Sponsored,
}

/// Why a member left the member list.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemovalReason {
    /// A ban that takes effect removes them (directly, through the member who
    /// invited them, or in a mutual-ban cycle).
    Banned,
    /// Anything else: inactivity, or the room's member cap.
    Pruned,
}

/// The fields of `ban_added` and `ban_removed`.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct BanFields {
    pub room: String,
    pub ban_id: String,
    pub banned_member: String,
    pub banned_member_verifying_key: Option<String>,
    pub banned_by: String,
    pub banned_by_verifying_key: Option<String>,
    pub banned_at: String,
    pub provisional: bool,
    /// Whether the ban removes anyone. A ban whose issuer lacks authority,
    /// or that a mutual ban or the owner's ban overrides, stays on the list
    /// without effect.
    pub effective: bool,
}

/// One room event. Serializes to the JSON object a stream prints; `Display`
/// is the human-readable line.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RoomEvent {
    ConfigChanged {
        room: String,
        configuration_version: u32,
        previous_configuration_version: u32,
        changed: Vec<&'static str>,
    },
    BanAdded(BanFields),
    BanRemoved(BanFields),
    MemberRemoved {
        room: String,
        member: String,
        member_verifying_key: String,
        nickname: Option<String>,
        provisional: bool,
        reason: RemovalReason,
    },
    MemberAdded {
        room: String,
        member: String,
        member_verifying_key: String,
        nickname: Option<String>,
        how: JoinMethod,
        provisional: bool,
        invited_by: Option<String>,
        invited_by_verifying_key: Option<String>,
    },
    NicknameChanged {
        room: String,
        member: String,
        member_verifying_key: Option<String>,
        previous_nickname: Option<String>,
        nickname: String,
    },
}

impl RoomEvent {
    /// The `--events` kind that selects this event.
    pub fn kind(&self) -> StreamEventKind {
        match self {
            Self::ConfigChanged { .. } => StreamEventKind::Config,
            Self::BanAdded(_) | Self::BanRemoved(_) => StreamEventKind::Bans,
            Self::MemberRemoved { .. } | Self::MemberAdded { .. } => StreamEventKind::Members,
            Self::NicknameChanged { .. } => StreamEventKind::Nicknames,
        }
    }

    /// The line a stream prints for this event.
    pub fn line(&self, format: &OutputFormat) -> Result<String> {
        Ok(match format {
            OutputFormat::Json => serde_json::to_string(self)?,
            OutputFormat::Human => self.to_string(),
        })
    }
}

/// `id`, followed by its escaped nickname when there is one.
fn who(id: &str, nickname: &Option<String>) -> String {
    match nickname {
        Some(n) => format!("{id} ({})", display_nickname(n)),
        None => id.to_string(),
    }
}

impl fmt::Display for RoomEvent {
    /// Nicknames are attacker-controlled: every one is escaped here.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigChanged {
                configuration_version,
                previous_configuration_version,
                changed,
                ..
            } => write!(
                f,
                "[config] version {previous_configuration_version} -> \
                 {configuration_version}: {}",
                changed.join(", ")
            ),
            Self::BanAdded(b) | Self::BanRemoved(b) => write!(
                f,
                "[{}] {} by {}{}",
                if matches!(self, Self::BanAdded(_)) {
                    "ban added"
                } else {
                    "ban removed"
                },
                b.banned_member,
                b.banned_by,
                if b.effective { "" } else { " (no effect)" }
            ),
            Self::MemberRemoved {
                member,
                nickname,
                reason,
                ..
            } => write!(
                f,
                "[member removed] {} ({})",
                who(member, nickname),
                match reason {
                    RemovalReason::Banned => "banned",
                    RemovalReason::Pruned => "pruned",
                }
            ),
            Self::MemberAdded {
                member,
                nickname,
                how,
                invited_by,
                ..
            } => {
                let by = invited_by.as_deref().unwrap_or("?");
                let how = match how {
                    JoinMethod::Invited => format!("invited by {by}"),
                    JoinMethod::Sponsored => format!("sponsored by {by}"),
                    JoinMethod::ProofOfWork => "provisional, proof of work".to_string(),
                };
                write!(f, "[member added] {} ({how})", who(member, nickname))
            }
            Self::NicknameChanged {
                member,
                previous_nickname,
                nickname,
                ..
            } => write!(
                f,
                "[nickname] {member}: {} -> {}",
                previous_nickname
                    .as_deref()
                    .map(display_nickname)
                    .unwrap_or_else(|| "(none)".to_string()),
                display_nickname(nickname)
            ),
        }
    }
}

// --- the tracker --------------------------------------------------------------------

/// Tracks the room state a stream has seen and turns each new state into the
/// selected room events.
pub struct RoomEventTracker {
    selection: EventSelection,
    baseline: Option<ChatRoomStateV1>,
}

impl RoomEventTracker {
    pub fn new(selection: &EventSelection) -> Self {
        Self {
            selection: selection.clone(),
            baseline: None,
        }
    }

    /// Whether any room kind is selected. When not (the default), the
    /// tracker keeps no state and prints nothing.
    pub fn is_enabled(&self) -> bool {
        self.selection.room_diffs().next().is_some()
    }

    /// Record `state` as the baseline without emitting anything, the same way
    /// a stream seeds its seen-message set: the room as it is at start is not
    /// reported. The baseline is the state after the room's cleanup rules,
    /// so the first comparison does not report what cleanup alone removes.
    pub fn seed(&mut self, state: &ChatRoomStateV1, room_owner_key: &VerifyingKey) {
        if !self.is_enabled() {
            return;
        }
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        let baseline = state.normalized(&params).unwrap_or_else(|e| {
            tracing::warn!("room events: seeding from a state that does not normalize ({e})");
            state.clone()
        });
        tracing::debug!("room events: baseline seeded");
        self.baseline = Some(baseline);
    }

    /// The events between what the stream has seen and `state`. With no
    /// baseline yet this seeds.
    pub fn observe(
        &mut self,
        state: &ChatRoomStateV1,
        room_owner_key: &VerifyingKey,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Vec<RoomEvent> {
        if !self.is_enabled() {
            return Vec::new();
        }
        let Some(prev) = self.baseline.as_ref() else {
            self.seed(state, room_owner_key);
            return Vec::new();
        };
        // The usual case for a quiet room: nothing to merge or compare.
        if prev == state {
            return Vec::new();
        }
        // Merge the NEW state into what has been seen, never the other way:
        // the new state's configuration may lower a cap (`max_members`,
        // `max_user_bans`) below what the baseline holds, and a merge refuses
        // a state beyond the receiver's caps unless its configuration
        // outranks the receiver's. An older state merges to the baseline and
        // reports nothing. See the module docs.
        //
        // So a merge is refused only for a state whose configuration does not
        // outrank the baseline's and which holds more than the baseline's
        // caps allow: a stale replica from before the owner lowered a cap.
        // Keep the baseline; adopting that state would re-report everything
        // since it once the current state arrives again.
        let mut seen = prev.clone();
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        if let Err(e) = seen.merge_from(&params, state) {
            tracing::warn!(
                "room events: ignoring a room state that does not merge with the one \
                 already seen ({e})"
            );
            return Vec::new();
        }
        let events = room_events(prev, &seen, room_owner_key, secrets, &self.selection);
        tracing::debug!("room events: compared a state, {} event(s)", events.len());
        self.baseline = Some(seen);
        events
    }

    /// [`Self::observe`], printing each event as one line on stdout.
    pub fn emit(
        &mut self,
        state: &ChatRoomStateV1,
        room_owner_key: &VerifyingKey,
        format: &OutputFormat,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Result<()> {
        let events = self.observe(state, room_owner_key, secrets);
        if events.is_empty() {
            return Ok(());
        }
        let mut out = std::io::stdout().lock();
        for event in &events {
            writeln!(out, "{}", event.line(format)?)?;
        }
        out.flush()?;
        Ok(())
    }
}

/// Every selected room event between `prev` and `cur`, in kind order.
pub fn room_events(
    prev: &ChatRoomStateV1,
    cur: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
    selection: &EventSelection,
) -> Vec<RoomEvent> {
    let diff = Diff::new(prev, cur, room_owner_key, secrets);
    selection
        .room_diffs()
        .flat_map(|events| events(&diff))
        .collect()
}

// --- what a diff reads --------------------------------------------------------------

/// Two room states and what the room kinds read from each, computed once.
pub struct Diff<'a> {
    pub prev: View<'a>,
    pub cur: View<'a>,
    pub room_owner_key: &'a VerifyingKey,
    pub secrets: &'a HashMap<u32, [u8; 32]>,
    /// The room's owner key in base58: every event's `room` field.
    pub room: String,
    /// Each state's bans resolved over the members of BOTH states: which
    /// take effect, and whom they remove. A state may no longer hold the
    /// records of the members a ban removed (the target's invitees, or both
    /// sides of a mutual ban), and alone could not judge the ban.
    prev_bans: BanResolution,
    cur_bans: BanResolution,
}

impl<'a> Diff<'a> {
    pub fn new(
        prev: &'a ChatRoomStateV1,
        cur: &'a ChatRoomStateV1,
        room_owner_key: &'a VerifyingKey,
        secrets: &'a HashMap<u32, [u8; 32]>,
    ) -> Self {
        let mut known = cur.members.clone();
        let present: HashSet<MemberId> = known.members.iter().map(|m| m.member.id()).collect();
        known.members.extend(
            prev.members
                .members
                .iter()
                .filter(|m| !present.contains(&m.member.id()))
                .cloned(),
        );
        let params = ChatRoomParametersV1 {
            owner: *room_owner_key,
        };
        let resolve = |s: &ChatRoomStateV1| {
            known.resolve_bans(&s.ban_evidence, &s.bans, &s.member_info, &params)
        };
        let (prev_bans, cur_bans) = (resolve(prev), resolve(cur));
        Self {
            prev: View::of(prev, secrets),
            cur: View::of(cur, secrets),
            room_owner_key,
            secrets,
            room: b58(room_owner_key),
            prev_bans,
            cur_bans,
        }
    }

    /// The full key of `id` in base58, from the current state and then the
    /// previous one.
    fn key_b58(&self, id: MemberId) -> Option<String> {
        key_of(&[self.cur.state, self.prev.state], self.room_owner_key, id).map(|vk| b58(&vk))
    }
}

/// One room state with its membership, nicknames and bans resolved.
pub struct View<'a> {
    pub state: &'a ChatRoomStateV1,
    /// Full members: key and inviter.
    members: BTreeMap<MemberId, (VerifyingKey, MemberId)>,
    /// Provisional entries with an unambiguous key, not shadowed by a member.
    /// An id two entries hold under different keys (a 64-bit id collision,
    /// not constructible in practice) counts as absent until cleanup keeps
    /// one of them.
    provisional: BTreeMap<MemberId, VerifyingKey>,
    /// Each member's canonical nickname, `None` when it cannot be decrypted.
    /// An unreadable nickname is never reported, as a nickname or a change.
    nicknames: HashMap<MemberId, Option<String>>,
    /// Every ban, keyed by its `ban_id`.
    bans: BTreeMap<String, BanRecord>,
    /// The targets of provisional bans.
    provisionally_banned: HashSet<MemberId>,
}

impl<'a> View<'a> {
    fn of(state: &'a ChatRoomStateV1, secrets: &HashMap<u32, [u8; 32]>) -> Self {
        let members: BTreeMap<_, _> = state
            .members
            .members
            .iter()
            .map(|m| (m.member.id(), (m.member.member_vk, m.member.invited_by)))
            .collect();
        let provisional = state
            .provisional
            .key_map()
            .into_iter()
            .filter_map(|(id, vk)| vk.map(|vk| (id, vk)))
            .filter(|(id, _)| !members.contains_key(id))
            .collect();

        // Group the records by member first: `canonical` scans the whole
        // list, so calling it once per member on the full list is quadratic.
        let mut by_member: HashMap<MemberId, MemberInfoV1> = HashMap::new();
        for info in &state.member_info.member_info {
            by_member
                .entry(info.member_info.member_id)
                .or_default()
                .member_info
                .push(info.clone());
        }
        let nicknames = by_member
            .into_iter()
            .filter_map(|(id, infos)| {
                let info = infos.canonical(id)?;
                Some((id, readable(&info.member_info.preferred_nickname, secrets)))
            })
            .collect();

        let mut bans = BTreeMap::new();
        for ban in &state.bans.0 {
            let id = ban.id();
            bans.insert(
                id.0 .0.to_string(),
                BanRecord {
                    banned_member: ban.ban.banned_user,
                    banned_by: ban.banned_by,
                    banned_at: ban.ban.banned_at,
                    member_ban: Some(id),
                },
            );
        }
        for ban in &state.provisional.bans {
            let digest = river_core::room_state::provisional::ban_digest(ban);
            let hex: String = digest.0.iter().map(|b| format!("{b:02x}")).collect();
            bans.insert(
                format!("p{hex}"),
                BanRecord {
                    banned_member: ban.ban.target,
                    banned_by: ban.ban.banned_by,
                    banned_at: ban.ban.banned_at,
                    member_ban: None,
                },
            );
        }
        let provisionally_banned = state
            .provisional
            .bans
            .iter()
            .map(|b| b.ban.target)
            .collect();

        Self {
            state,
            members,
            provisional,
            nicknames,
            bans,
            provisionally_banned,
        }
    }

    fn contains(&self, id: &MemberId) -> bool {
        self.members.contains_key(id) || self.provisional.contains_key(id)
    }

    fn ids(&self) -> BTreeSet<MemberId> {
        self.members
            .keys()
            .chain(self.provisional.keys())
            .copied()
            .collect()
    }

    /// The member's readable nickname.
    fn nickname(&self, id: MemberId) -> Option<String> {
        self.nicknames.get(&id).cloned().flatten()
    }
}

/// A ban, from either list, reduced to what an event reports.
struct BanRecord {
    banned_member: MemberId,
    banned_by: MemberId,
    banned_at: river_core::SignedTime,
    /// The member ban's id, or `None` for a provisional ban.
    member_ban: Option<river_core::room_state::ban::BanId>,
}

impl BanRecord {
    /// `resolution` is the resolution of the state holding the ban.
    fn fields(&self, ban_id: &str, d: &Diff<'_>, resolution: &BanResolution) -> BanFields {
        BanFields {
            room: d.room.clone(),
            ban_id: ban_id.to_string(),
            banned_member: self.banned_member.to_string(),
            banned_member_verifying_key: d.key_b58(self.banned_member),
            banned_by: self.banned_by.to_string(),
            banned_by_verifying_key: d.key_b58(self.banned_by),
            banned_at: crate::signed_time::utc_datetime(self.banned_at).to_rfc3339(),
            provisional: self.member_ban.is_none(),
            // The room keeps a provisional ban only while its issuer (the
            // owner or an owner deputy) may issue it.
            effective: self
                .member_ban
                .as_ref()
                .is_none_or(|id| resolution.tier(id) != BanResolution::INERT),
        }
    }
}

// --- shared lookups -----------------------------------------------------------------

fn b58(vk: &VerifyingKey) -> String {
    bs58::encode(vk.as_bytes()).into_string()
}

/// `sealed` as text, or `None` when it cannot be decrypted with `secrets`.
fn readable(sealed: &SealedBytes, secrets: &HashMap<u32, [u8; 32]>) -> Option<String> {
    river_core::ecies::unseal_bytes_with_secrets(sealed, secrets)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// The full key of `id`, looked up in each state in turn: the owner, members,
/// provisional entries, then ban evidence (a banned member who has left the
/// member list is usually still held there).
fn key_of(
    states: &[&ChatRoomStateV1],
    room_owner_key: &VerifyingKey,
    id: MemberId,
) -> Option<VerifyingKey> {
    states.iter().find_map(|s| {
        crate::deputies::verifying_key_of(s, room_owner_key, id).or_else(|| {
            s.ban_evidence
                .members
                .iter()
                .find(|m| m.member.id() == id)
                .map(|m| m.member.member_vk)
        })
    })
}

// --- the room kinds -----------------------------------------------------------------

/// `config_changed`: the owner re-signed the configuration with different
/// contents.
fn config_events(d: &Diff<'_>) -> Vec<RoomEvent> {
    let (p, c) = (
        &d.prev.state.configuration.configuration,
        &d.cur.state.configuration.configuration,
    );
    let changed = changed_config_fields(p, c, d.secrets);
    if changed.is_empty() {
        return Vec::new();
    }
    vec![RoomEvent::ConfigChanged {
        room: d.room.clone(),
        configuration_version: c.configuration_version,
        previous_configuration_version: p.configuration_version,
        changed,
    }]
}

/// Whether two sealed values differ in what they say. A re-seal of the same
/// text (a private room's secret rotation) is not a change, and a value that
/// cannot be decrypted on either side is not reported.
fn sealed_differs(a: &SealedBytes, b: &SealedBytes, secrets: &HashMap<u32, [u8; 32]>) -> bool {
    match (readable(a, secrets), readable(b, secrets)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// The names of the configuration fields that differ, in declaration order.
/// `display` is reported as `name` and `description`.
pub(crate) fn changed_config_fields(
    p: &Configuration,
    c: &Configuration,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Vec<&'static str> {
    let description_differs = match (&p.display.description, &c.display.description) {
        (None, None) => false,
        (Some(a), Some(b)) => sealed_differs(a, b, secrets),
        _ => true,
    };
    let checks = [
        (p.privacy_mode != c.privacy_mode, "privacy_mode"),
        (
            sealed_differs(&p.display.name, &c.display.name, secrets),
            "name",
        ),
        (description_differs, "description"),
        (
            p.max_recent_messages != c.max_recent_messages,
            "max_recent_messages",
        ),
        (p.max_user_bans != c.max_user_bans, "max_user_bans"),
        (p.max_message_size != c.max_message_size, "max_message_size"),
        (
            p.max_nickname_size != c.max_nickname_size,
            "max_nickname_size",
        ),
        (p.max_members != c.max_members, "max_members"),
        (p.max_room_name != c.max_room_name, "max_room_name"),
        (
            p.max_room_description != c.max_room_description,
            "max_room_description",
        ),
        (
            p.max_direct_messages != c.max_direct_messages,
            "max_direct_messages",
        ),
        (p.public_admission != c.public_admission, "public_admission"),
    ];
    let mut changed: Vec<&'static str> = checks
        .into_iter()
        .filter_map(|(differs, name)| differs.then_some(name))
        .collect();
    // A field added to `Configuration` after this list was written still
    // counts, as `other`. The version and the sealed display bytes do not:
    // a re-sign that only re-seals the same name (a private room's secret
    // rotation) changes nothing a reader sees.
    let mut rest = c.clone();
    rest.configuration_version = p.configuration_version;
    rest.display = p.display.clone();
    if changed.is_empty() && rest != *p {
        changed.push("other");
    }
    changed
}

/// `ban_added` and `ban_removed`, for member bans and provisional bans.
fn ban_events(d: &Diff<'_>) -> Vec<RoomEvent> {
    let added = d
        .cur
        .bans
        .iter()
        .filter(|(id, _)| !d.prev.bans.contains_key(*id))
        .map(|(id, ban)| RoomEvent::BanAdded(ban.fields(id, d, &d.cur_bans)));
    let removed = d
        .prev
        .bans
        .iter()
        .filter(|(id, _)| !d.cur.bans.contains_key(*id))
        .map(|(id, ban)| RoomEvent::BanRemoved(ban.fields(id, d, &d.prev_bans)));
    added.chain(removed).collect()
}

/// `member_removed` then `member_added`, each ordered by member id. A
/// provisional entry that becomes a full member is one `member_added` with
/// `how: "sponsored"`, not a removal.
fn member_events(d: &Diff<'_>) -> Vec<RoomEvent> {
    let (prev, cur) = (&d.prev, &d.cur);
    let mut events = Vec::new();

    for id in prev.ids() {
        if cur.contains(&id) {
            continue;
        }
        let (vk, provisional) = match prev.members.get(&id) {
            Some((vk, _)) => (*vk, false),
            None => (prev.provisional[&id], true),
        };
        // A provisional entry goes when a provisional ban names it, and also
        // when a member ban does (cleanup step P2).
        let banned = d.cur_bans.removed.contains(&id)
            || (provisional && cur.provisionally_banned.contains(&id));
        events.push(RoomEvent::MemberRemoved {
            room: d.room.clone(),
            member: id.to_string(),
            member_verifying_key: b58(&vk),
            nickname: prev.nickname(id),
            provisional,
            reason: if banned {
                RemovalReason::Banned
            } else {
                RemovalReason::Pruned
            },
        });
    }

    let mut added: BTreeMap<MemberId, RoomEvent> = BTreeMap::new();
    for (id, vk) in &cur.provisional {
        if prev.contains(id) {
            continue;
        }
        let how = match d
            .cur
            .state
            .provisional
            .entries
            .iter()
            .find(|e| e.member_id() == *id)
            .map(|e| &e.provisional.evidence)
        {
            Some(AdmissionEvidence::Pow { .. }) | None => JoinMethod::ProofOfWork,
        };
        added.insert(
            *id,
            RoomEvent::MemberAdded {
                room: d.room.clone(),
                member: id.to_string(),
                member_verifying_key: b58(vk),
                nickname: cur.nickname(*id),
                how,
                provisional: true,
                invited_by: None,
                invited_by_verifying_key: None,
            },
        );
    }
    for (id, (vk, inviter)) in &cur.members {
        let how = if prev.members.contains_key(id) {
            continue;
        } else if prev.provisional.contains_key(id) {
            JoinMethod::Sponsored
        } else {
            JoinMethod::Invited
        };
        added.insert(
            *id,
            RoomEvent::MemberAdded {
                room: d.room.clone(),
                member: id.to_string(),
                member_verifying_key: b58(vk),
                nickname: cur.nickname(*id),
                how,
                provisional: false,
                invited_by: Some(inviter.to_string()),
                invited_by_verifying_key: d.key_b58(*inviter),
            },
        );
    }
    events.extend(added.into_values());
    events
}

/// `nickname_changed`, for the owner and for members present in both states.
/// A member who joins with a nickname has it on `member_added`. Nothing is
/// reported when either side's nickname is unreadable, or when the new one is
/// missing (a record that disappears is not a rename).
fn nickname_events(d: &Diff<'_>) -> Vec<RoomEvent> {
    let mut ids: BTreeSet<MemberId> = d
        .cur
        .ids()
        .into_iter()
        .filter(|id| d.prev.contains(id))
        .collect();
    ids.insert(MemberId::from(d.room_owner_key));
    ids.into_iter()
        .filter_map(|id| {
            let new = d.cur.nickname(id)?;
            // A previous record that cannot be read is unknown, not "none".
            let old = match d.prev.nicknames.get(&id) {
                Some(None) => return None,
                Some(Some(old)) => Some(old.clone()),
                None => None,
            };
            if old.as_ref() == Some(&new) {
                return None;
            }
            Some(RoomEvent::NicknameChanged {
                room: d.room.clone(),
                member: id.to_string(),
                member_verifying_key: d.key_b58(id),
                previous_nickname: old,
                nickname: new,
            })
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
    use river_core::room_state::configuration::AuthorizedConfigurationV1;
    use river_core::room_state::member::{AuthorizedMember, Member};
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use river_core::room_state::privacy::RoomDisplayMetadata;
    use river_core::room_state::provisional::{
        AuthorizedProvisionalBan, AuthorizedProvisionalMember, ProvisionalBan, ProvisionalMember,
    };
    use serde_json::{json, Value};
    use std::time::{Duration, SystemTime};

    const ALL: [StreamEventKind; 1] = [StreamEventKind::All];

    struct Room {
        owner: SigningKey,
        state: ChatRoomStateV1,
    }

    fn sk(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    fn id(k: &SigningKey) -> MemberId {
        MemberId::from(&k.verifying_key())
    }

    fn vk58(k: &SigningKey) -> String {
        b58(&k.verifying_key())
    }

    fn at(secs: u64) -> river_core::SignedTime {
        (SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).into()
    }

    fn no_secrets() -> HashMap<u32, [u8; 32]> {
        HashMap::new()
    }

    impl Room {
        fn new() -> Self {
            let owner = sk(1);
            let config = Configuration {
                owner_member_id: id(&owner),
                ..Default::default()
            };
            let state = ChatRoomStateV1 {
                configuration: AuthorizedConfigurationV1::new(config, &owner),
                ..Default::default()
            };
            Room { owner, state }
        }

        fn owner_vk(&self) -> VerifyingKey {
            self.owner.verifying_key()
        }

        fn invite(&mut self, member: &SigningKey, inviter: &SigningKey) {
            let m = Member {
                owner_member_id: id(&self.owner),
                invited_by: id(inviter),
                member_vk: member.verifying_key(),
            };
            self.state
                .members
                .members
                .push(AuthorizedMember::new(m, inviter));
        }

        fn remove(&mut self, member: &SigningKey) {
            self.state
                .members
                .members
                .retain(|m| m.member.id() != id(member));
        }

        fn admit_pow(&mut self, member: &SigningKey) {
            let owner_vk = self.owner_vk();
            self.state
                .provisional
                .entries
                .push(AuthorizedProvisionalMember::new(
                    &owner_vk,
                    ProvisionalMember {
                        member_vk: member.verifying_key(),
                        evidence: AdmissionEvidence::Pow { nonce: 7 },
                    },
                    member,
                ));
        }

        fn info(&mut self, member: &SigningKey, info: MemberInfo) {
            let mid = id(member);
            self.state
                .member_info
                .member_info
                .retain(|i| i.member_info.member_id != mid);
            self.state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(info, member));
        }

        fn nick(&mut self, member: &SigningKey, version: u32, name: &str) {
            self.info(
                member,
                MemberInfo::new_public(id(member), version, name.to_string()),
            );
        }

        fn ban(&mut self, target: &SigningKey, by: &SigningKey) {
            self.ban_at(id(target), by, 1_000);
        }

        fn ban_at(&mut self, target: MemberId, by: &SigningKey, secs: u64) {
            self.state.bans.0.push(AuthorizedUserBan::new(
                UserBan {
                    owner_member_id: id(&self.owner),
                    banned_at: at(secs),
                    banned_user: target,
                },
                id(by),
                by,
            ));
        }

        /// Open the room to proof-of-work admission at difficulty 0, holding
        /// at most `pool` provisional authors.
        fn open(&mut self, pool: u32) {
            self.configure(|c| {
                c.max_recent_messages = 20;
                c.public_admission = Some(river_core::room_state::provisional::PublicRoomPolicy {
                    listed: false,
                    max_provisional: pool,
                    max_provisional_messages: 10,
                    max_provisional_bans: 4,
                    pow: Some(river_core::room_state::provisional::PowPolicy {
                        difficulty_bits: 0,
                        epoch: 0,
                    }),
                })
            });
        }

        /// A message from `member`, so cleanup keeps them as active.
        fn say(&mut self, member: &SigningKey, secs: u64) {
            use river_core::room_state::message::{
                AuthorizedMessageV1, MessageV1, RoomMessageBody,
            };
            self.state
                .recent_messages
                .messages
                .push(AuthorizedMessageV1::new(
                    MessageV1 {
                        room_owner: id(&self.owner),
                        author: id(member),
                        time: at(secs),
                        content: RoomMessageBody::public(format!("hello {secs}")),
                    },
                    member,
                ));
        }

        /// The state as the network holds it: merged, so cleaned up.
        fn normalized(&self) -> ChatRoomStateV1 {
            let params = ChatRoomParametersV1 {
                owner: self.owner_vk(),
            };
            let s = self.state.normalized(&params).expect("normalizes");
            assert_eq!(s.normalized(&params).unwrap(), s, "a fixpoint");
            s
        }

        fn configure(&mut self, change: impl FnOnce(&mut Configuration)) {
            let mut c = self.state.configuration.configuration.clone();
            c.configuration_version += 1;
            change(&mut c);
            self.state.configuration = AuthorizedConfigurationV1::new(c, &self.owner);
        }

        fn typed(&self, prev: &ChatRoomStateV1, kinds: &[StreamEventKind]) -> Vec<RoomEvent> {
            room_events(
                prev,
                &self.state,
                &self.owner_vk(),
                &no_secrets(),
                &EventSelection::new(kinds),
            )
        }

        fn events(&self, prev: &ChatRoomStateV1, kinds: &[StreamEventKind]) -> Vec<Value> {
            json_of(self.typed(prev, kinds))
        }
    }

    fn json_of(events: Vec<RoomEvent>) -> Vec<Value> {
        events
            .into_iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .collect()
    }

    fn types(events: &[Value]) -> Vec<&str> {
        events.iter().map(|e| e["type"].as_str().unwrap()).collect()
    }

    // --- membership ---------------------------------------------------------------

    #[test]
    fn invited_member_is_added_with_the_inviters_full_key() {
        let mut room = Room::new();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &room.owner.clone());
        let prev = room.state.clone();
        room.invite(&bob, &alice);
        room.nick(&bob, 1, "Bob");

        assert_eq!(
            room.events(&prev, &ALL),
            vec![json!({
                "type": "member_added",
                "room": b58(&room.owner_vk()),
                "member": id(&bob).to_string(),
                "member_verifying_key": vk58(&bob),
                "nickname": "Bob",
                "how": "invited",
                "provisional": false,
                "invited_by": id(&alice).to_string(),
                "invited_by_verifying_key": vk58(&alice),
            })],
            "a new member's nickname rides on member_added, not a nickname_changed"
        );
    }

    #[test]
    fn owner_invite_resolves_the_owner_key() {
        let mut room = Room::new();
        let prev = room.state.clone();
        room.invite(&sk(2), &room.owner.clone());
        let events = room.events(&prev, &[StreamEventKind::Members]);
        assert_eq!(events[0]["invited_by_verifying_key"], vk58(&room.owner));
    }

    #[test]
    fn proof_of_work_admission_is_a_provisional_member_added() {
        let mut room = Room::new();
        let prev = room.state.clone();
        let carol = sk(4);
        room.admit_pow(&carol);

        let events = room.events(&prev, &ALL);
        assert_eq!(types(&events), ["member_added"]);
        let e = &events[0];
        assert_eq!(e["how"], "proof_of_work");
        assert_eq!(e["provisional"], true);
        assert_eq!(e["member_verifying_key"], vk58(&carol));
        assert_eq!(e["invited_by"], Value::Null);
        assert_eq!(e["invited_by_verifying_key"], Value::Null);
    }

    #[test]
    fn provisional_member_becoming_a_full_member_is_sponsored() {
        let mut room = Room::new();
        let (alice, carol) = (sk(2), sk(4));
        room.invite(&alice, &room.owner.clone());
        room.admit_pow(&carol);
        let prev = room.state.clone();
        // Sponsorship: a members record for the same key; cleanup drops the
        // provisional entry.
        room.invite(&carol, &alice);
        room.state.provisional.entries.clear();

        let events = room.events(&prev, &ALL);
        assert_eq!(
            types(&events),
            ["member_added"],
            "sponsorship must not also read as the provisional entry being removed"
        );
        assert_eq!(events[0]["how"], "sponsored");
        assert_eq!(events[0]["provisional"], false);
        assert_eq!(events[0]["invited_by"], id(&alice).to_string());
        assert_eq!(events[0]["invited_by_verifying_key"], vk58(&alice));
    }

    fn removals(events: &[Value]) -> BTreeMap<String, String> {
        events
            .iter()
            .filter(|e| e["type"] == "member_removed")
            .map(|e| {
                (
                    e["member_verifying_key"].as_str().unwrap().to_string(),
                    e["reason"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn member_removed_is_pruned_or_banned() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.invite(&bob, &owner);
        room.nick(&alice, 1, "Alice");
        let prev = room.state.clone();
        room.remove(&alice);
        room.remove(&bob);
        room.ban(&bob, &owner);

        let events = room.events(&prev, &[StreamEventKind::Members]);
        assert_eq!(
            removals(&events),
            BTreeMap::from([
                (vk58(&alice), "pruned".to_string()),
                (vk58(&bob), "banned".to_string()),
            ])
        );
        let alice_event = events
            .iter()
            .find(|e| e["member_verifying_key"] == vk58(&alice))
            .unwrap();
        assert_eq!(alice_event["nickname"], "Alice");
        assert_eq!(alice_event["provisional"], false);
    }

    /// Removing a member removes everyone they invited. Those invitees were
    /// removed by the ban too, though no ban names them.
    #[test]
    fn a_banned_members_invitees_are_removed_as_banned() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.invite(&bob, &alice);
        let prev = room.state.clone();
        room.ban(&alice, &owner);
        room.remove(&alice);
        room.remove(&bob);

        let events = room.events(&prev, &[StreamEventKind::Members]);
        assert_eq!(
            removals(&events),
            BTreeMap::from([
                (vk58(&alice), "banned".to_string()),
                (vk58(&bob), "banned".to_string()),
            ])
        );
    }

    /// A ban with no effect (here an issuer with no authority over the target)
    /// stays on the list. It must not label its target's later prune as a ban.
    #[test]
    fn an_ineffective_ban_neither_removes_nor_labels_a_prune() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, dave) = (sk(2), sk(5));
        room.invite(&alice, &owner);
        room.invite(&dave, &owner);
        let prev = room.state.clone();
        room.ban(&dave, &alice);
        room.remove(&dave);

        let events = room.events(&prev, &[StreamEventKind::Members, StreamEventKind::Bans]);
        assert_eq!(types(&events), ["ban_added", "member_removed"]);
        assert_eq!(events[0]["effective"], false);
        assert_eq!(events[1]["reason"], "pruned");
    }

    /// A mutual ban between two moderators removes both, and each ban takes
    /// effect (closing the cycle).
    #[test]
    fn a_mutual_ban_removes_both_as_banned() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.invite(&bob, &owner);
        let mut grant = MemberInfo::new_public(id(&owner), 1, "Owner".into());
        grant.deputies = vec![id(&alice), id(&bob)];
        room.info(&owner, grant);
        let prev = room.state.clone();
        room.ban(&bob, &alice);
        room.ban(&alice, &bob);
        room.remove(&alice);
        room.remove(&bob);

        let events = room.events(&prev, &[StreamEventKind::Members, StreamEventKind::Bans]);
        assert_eq!(
            removals(&events),
            BTreeMap::from([
                (vk58(&alice), "banned".to_string()),
                (vk58(&bob), "banned".to_string()),
            ])
        );
        let bans: Vec<_> = events.iter().filter(|e| e["type"] == "ban_added").collect();
        assert_eq!(bans.len(), 2);
        assert!(bans.iter().all(|b| b["effective"] == true), "{bans:?}");
    }

    #[test]
    fn provisional_member_dropped_is_removed_not_sponsored() {
        let mut room = Room::new();
        let carol = sk(4);
        room.admit_pow(&carol);
        let prev = room.state.clone();
        room.state.provisional.entries.clear();

        let events = room.events(&prev, &ALL);
        assert_eq!(types(&events), ["member_removed"]);
        assert_eq!(events[0]["provisional"], true);
        assert_eq!(events[0]["reason"], "pruned");
        assert_eq!(events[0]["member_verifying_key"], vk58(&carol));
    }

    // --- bans -----------------------------------------------------------------------

    #[test]
    fn ban_added_and_removed_carry_both_full_keys() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.invite(&bob, &alice);
        let prev = room.state.clone();
        // A ban removes its target, so the target's key is only in the
        // previous state.
        room.ban(&bob, &alice);
        room.remove(&bob);

        let added = room.events(&prev, &[StreamEventKind::Bans]);
        assert_eq!(types(&added), ["ban_added"]);
        let e = &added[0];
        assert_eq!(e["banned_member"], id(&bob).to_string());
        assert_eq!(e["banned_member_verifying_key"], vk58(&bob));
        assert_eq!(e["banned_by"], id(&alice).to_string());
        assert_eq!(e["banned_by_verifying_key"], vk58(&alice));
        assert_eq!(e["banned_at"], "1970-01-01T00:16:40+00:00");
        assert_eq!(e["provisional"], false);
        assert_eq!(e["ban_id"], room.state.bans.0[0].id().0 .0.to_string());

        // The ban falls off the list (e.g. the `max_user_bans` cap).
        let banned = room.state.clone();
        room.state.bans.0.clear();
        let removed = room.events(&banned, &[StreamEventKind::Bans]);
        assert_eq!(types(&removed), ["ban_removed"]);
        assert_eq!(removed[0]["ban_id"], e["ban_id"]);
        assert_eq!(removed[0]["banned_by_verifying_key"], vk58(&alice));
    }

    #[test]
    fn owner_ban_is_effective_and_resolves_keys_from_ban_evidence() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let bob = sk(3);
        room.invite(&bob, &owner);
        let held = room.state.members.members.pop().unwrap();
        room.state.ban_evidence.members.push(held);
        let prev = room.state.clone();
        room.ban(&bob, &owner);

        let events = room.events(&prev, &[StreamEventKind::Bans]);
        assert_eq!(events[0]["banned_member_verifying_key"], vk58(&bob));
        assert_eq!(events[0]["banned_by_verifying_key"], vk58(&owner));
        assert_eq!(events[0]["effective"], true);
    }

    #[test]
    fn provisional_ban_is_reported_as_provisional() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let carol = sk(4);
        room.admit_pow(&carol);
        let prev = room.state.clone();
        let owner_vk = room.owner_vk();
        room.state
            .provisional
            .bans
            .push(AuthorizedProvisionalBan::new(
                &owner_vk,
                ProvisionalBan {
                    banned_by: id(&owner),
                    banned_at: at(2_000),
                    target: id(&carol),
                },
                &owner,
            ));
        room.state.provisional.entries.clear();

        let events = room.events(&prev, &ALL);
        assert_eq!(types(&events), ["ban_added", "member_removed"]);
        assert_eq!(events[0]["provisional"], true);
        assert_eq!(events[0]["effective"], true);
        assert!(events[0]["ban_id"].as_str().unwrap().starts_with('p'));
        assert_eq!(events[0]["banned_member_verifying_key"], vk58(&carol));
        assert_eq!(events[1]["reason"], "banned");
        assert_eq!(events[1]["provisional"], true);
    }

    // --- nicknames ------------------------------------------------------------------

    #[test]
    fn nickname_changed_reports_old_and_new() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        room.invite(&alice, &owner);
        room.nick(&alice, 1, "Alice");
        let prev = room.state.clone();
        room.nick(&alice, 2, "Alicia");
        room.nick(&owner, 1, "Owner");

        let events = room.events(&prev, &ALL);
        assert_eq!(types(&events), ["nickname_changed", "nickname_changed"]);
        let of = |k: &SigningKey| {
            events
                .iter()
                .find(|e| e["member"] == id(k).to_string())
                .unwrap()
        };
        assert_eq!(of(&alice)["previous_nickname"], "Alice");
        assert_eq!(of(&alice)["nickname"], "Alicia");
        assert_eq!(of(&alice)["member_verifying_key"], vk58(&alice));
        assert_eq!(of(&owner)["previous_nickname"], Value::Null);
        assert_eq!(of(&owner)["member_verifying_key"], vk58(&owner));
    }

    #[test]
    fn a_republished_identical_nickname_is_not_a_change() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        room.invite(&alice, &owner);
        room.nick(&alice, 1, "Alice");
        let prev = room.state.clone();
        room.nick(&alice, 2, "Alice");
        assert!(room.events(&prev, &ALL).is_empty());
    }

    /// `member_info` can arrive in a later update than the member record
    /// (freenet/river#304). The member is then added without a nickname and
    /// the nickname follows as a change from `null`.
    #[test]
    fn a_nickname_arriving_after_the_member_is_a_change_from_null() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        let start = room.state.clone();
        room.invite(&alice, &owner);
        let joined = room.state.clone();
        room.nick(&alice, 1, "Alice");

        let added = Room {
            owner: owner.clone(),
            state: joined.clone(),
        }
        .events(&start, &ALL);
        assert_eq!(types(&added), ["member_added"]);
        assert_eq!(added[0]["nickname"], Value::Null);

        let named = room.events(&joined, &ALL);
        assert_eq!(types(&named), ["nickname_changed"]);
        assert_eq!(named[0]["previous_nickname"], Value::Null);
        assert_eq!(named[0]["nickname"], "Alice");
    }

    fn sealed_nick(
        member: &SigningKey,
        version: u32,
        name: &str,
        secret_version: u32,
    ) -> MemberInfo {
        MemberInfo {
            member_id: id(member),
            version,
            preferred_nickname: river_core::ecies::seal_bytes(
                name.as_bytes(),
                &[secret_version as u8 + 40; 32],
                secret_version,
            ),
            deputies: Vec::new(),
            kem_public_key: None,
        }
    }

    /// In a private room riverctl cannot decrypt without the secret, an
    /// unreadable nickname is unknown: not reported as a nickname (the
    /// `[Encrypted: ...]` placeholder) and not as a change when it is
    /// re-sealed.
    #[test]
    fn an_unreadable_nickname_is_never_reported() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        let start = room.state.clone();
        room.invite(&alice, &owner);
        room.info(&alice, sealed_nick(&alice, 1, "Alice", 1));
        let joined = room.state.clone();
        let added = room.events(&start, &ALL);
        assert_eq!(added[0]["nickname"], Value::Null);

        room.info(&alice, sealed_nick(&alice, 2, "Alice", 2));
        assert!(room.events(&joined, &ALL).is_empty());
    }

    /// With the secrets, a re-seal of the same nickname under a new secret
    /// version (a secret rotation) is not a change; a new nickname is.
    #[test]
    fn a_resealed_nickname_is_compared_decrypted() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        room.invite(&alice, &owner);
        room.info(&alice, sealed_nick(&alice, 1, "Alice", 1));
        let prev = room.state.clone();
        room.info(&alice, sealed_nick(&alice, 2, "Alice", 2));
        let secrets = HashMap::from([(1, [41u8; 32]), (2, [42u8; 32])]);
        let sel = EventSelection::new(&ALL);
        let vk = room.owner_vk();
        assert!(room_events(&prev, &room.state, &vk, &secrets, &sel).is_empty());

        room.info(&alice, sealed_nick(&alice, 3, "Alicia", 2));
        let events = json_of(room_events(&prev, &room.state, &vk, &secrets, &sel));
        assert_eq!(types(&events), ["nickname_changed"]);
        assert_eq!(events[0]["previous_nickname"], "Alice");
        assert_eq!(events[0]["nickname"], "Alicia");
    }

    // --- configuration --------------------------------------------------------------

    /// Each of the twelve reported fields, changed alone, is reported alone.
    #[test]
    fn config_changed_names_each_field() {
        type Change = fn(&mut Configuration);
        let cases: [(&str, Change); 12] = [
            ("privacy_mode", |c| {
                c.privacy_mode = river_core::room_state::privacy::PrivacyMode::Private
            }),
            ("name", |c| {
                c.display = RoomDisplayMetadata::public("New".into(), c.display_description())
            }),
            ("description", |c| {
                c.display = RoomDisplayMetadata::public(c.display_name(), Some("About".into()))
            }),
            ("max_recent_messages", |c| c.max_recent_messages += 1),
            ("max_user_bans", |c| c.max_user_bans += 1),
            ("max_message_size", |c| c.max_message_size += 1),
            ("max_nickname_size", |c| c.max_nickname_size += 1),
            ("max_members", |c| c.max_members += 1),
            ("max_room_name", |c| c.max_room_name += 1),
            ("max_room_description", |c| c.max_room_description += 1),
            ("max_direct_messages", |c| c.max_direct_messages = Some(7)),
            ("public_admission", |c| {
                c.public_admission = Some(river_core::room_state::provisional::PublicRoomPolicy {
                    listed: true,
                    max_provisional: 4,
                    max_provisional_messages: 10,
                    max_provisional_bans: 4,
                    pow: None,
                })
            }),
        ];
        for (field, change) in cases {
            let mut room = Room::new();
            room.configure(|c| {
                c.display = RoomDisplayMetadata::public("Room".into(), None);
            });
            let prev = room.state.clone();
            room.configure(change);
            let events = room.events(&prev, &[StreamEventKind::Config]);
            assert_eq!(
                events,
                vec![json!({
                    "type": "config_changed",
                    "room": b58(&room.owner_vk()),
                    "configuration_version": 3,
                    "previous_configuration_version": 2,
                    "changed": [field],
                })],
                "{field}"
            );
        }
    }

    trait DisplayText {
        fn display_name(&self) -> String;
        fn display_description(&self) -> Option<String>;
    }

    impl DisplayText for Configuration {
        fn display_name(&self) -> String {
            readable(&self.display.name, &no_secrets()).unwrap()
        }
        fn display_description(&self) -> Option<String> {
            self.display
                .description
                .as_ref()
                .map(|d| readable(d, &no_secrets()).unwrap())
        }
    }

    /// A re-sign that changes nothing a reader sees (a bare version bump, or
    /// the same name re-sealed under a new secret) is not reported.
    #[test]
    fn a_config_resign_without_visible_change_is_not_reported() {
        let mut room = Room::new();
        let prev = room.state.clone();
        room.configure(|_| {});
        assert!(room.events(&prev, &ALL).is_empty(), "bare version bump");

        let seal =
            |text: &str, v: u32| river_core::ecies::seal_bytes(text.as_bytes(), &[v as u8; 32], v);
        let secrets = HashMap::from([(1, [1u8; 32]), (2, [2u8; 32])]);
        room.configure(|c| c.display.name = seal("Room", 1));
        let sealed_once = room.state.clone();
        room.configure(|c| c.display.name = seal("Room", 2));
        let vk = room.owner_vk();
        let sel = EventSelection::new(&ALL);
        assert!(room_events(&sealed_once, &room.state, &vk, &secrets, &sel).is_empty());
        room.configure(|c| c.display.name = seal("Renamed", 2));
        let events = json_of(room_events(&sealed_once, &room.state, &vk, &secrets, &sel));
        assert_eq!(events[0]["changed"], json!(["name"]));
    }

    // --- selection and order ----------------------------------------------------------

    #[test]
    fn only_the_requested_kinds_are_emitted_in_kind_order() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.nick(&alice, 1, "Alice");
        let prev = room.state.clone();
        room.invite(&bob, &owner);
        room.ban(&alice, &owner);
        room.remove(&alice);
        room.nick(&owner, 1, "Owner");
        room.configure(|c| c.max_members += 1);

        for (kind, want) in [
            (
                StreamEventKind::Members,
                vec!["member_removed", "member_added"],
            ),
            (StreamEventKind::Bans, vec!["ban_added"]),
            (StreamEventKind::Nicknames, vec!["nickname_changed"]),
            (StreamEventKind::Config, vec!["config_changed"]),
            (StreamEventKind::Messages, vec![]),
        ] {
            assert_eq!(types(&room.events(&prev, &[kind])), want, "{kind:?}");
        }
        assert_eq!(
            types(&room.events(&prev, &ALL)),
            [
                "config_changed",
                "ban_added",
                "member_removed",
                "member_added",
                "nickname_changed"
            ]
        );
        for event in room.typed(&prev, &ALL) {
            assert!(
                room.typed(&prev, &[event.kind()]).contains(&event),
                "{event:?} must be selected by its own kind"
            );
        }
    }

    /// No flag selects exactly the three message kinds that existed before
    /// freenet/river#1178. This is the compatibility contract: River Moderator
    /// rejects unknown event types.
    #[test]
    fn the_default_selection_is_the_original_three_kinds() {
        let default = EventSelection::new(&[]);
        assert_eq!(default, EventSelection::default());
        for kind in StreamEventKind::value_variants() {
            assert_eq!(
                default.contains(*kind),
                matches!(
                    kind,
                    StreamEventKind::Messages
                        | StreamEventKind::Reactions
                        | StreamEventKind::Deletes
                ),
                "{kind:?}"
            );
        }
        assert!(!RoomEventTracker::new(&default).is_enabled());
    }

    #[test]
    fn all_selects_every_kind_and_a_list_replaces_the_default() {
        let all = EventSelection::new(&ALL);
        for kind in StreamEventKind::value_variants() {
            assert_eq!(all.contains(*kind), *kind != StreamEventKind::All);
        }
        let members = EventSelection::new(&[StreamEventKind::Members]);
        assert!(members.contains(StreamEventKind::Members));
        assert!(!members.contains(StreamEventKind::Messages));
    }

    /// Every kind other than the message kinds and `all` must produce events.
    #[test]
    fn every_room_kind_has_a_diff() {
        for kind in StreamEventKind::value_variants() {
            assert_eq!(
                kind.room_diff().is_some(),
                !DEFAULT_KINDS.contains(kind) && *kind != StreamEventKind::All,
                "{kind:?}"
            );
        }
    }

    // --- output ---------------------------------------------------------------------

    /// One event of every type, from a scenario that produces all of them.
    fn one_of_each() -> Vec<RoomEvent> {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob, carol) = (sk(2), sk(3), sk(4));
        room.invite(&alice, &owner);
        room.invite(&bob, &owner);
        room.nick(&alice, 1, "Alice");
        room.ban(&carol, &owner);
        let prev = room.state.clone();
        room.invite(&carol, &owner);
        room.state.bans.0.clear();
        room.ban(&bob, &owner);
        room.remove(&bob);
        room.nick(&alice, 2, "Al\u{1b}[31mice");
        room.configure(|c| c.max_members += 1);
        let events = room.typed(&prev, &ALL);
        let mut names: Vec<String> = json_of(events.clone())
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "ban_added",
                "ban_removed",
                "config_changed",
                "member_added",
                "member_removed",
                "nickname_changed"
            ]
        );
        events
    }

    /// The human line for each type, with the attacker-controlled nickname
    /// escaped.
    #[test]
    fn human_lines_for_every_type() {
        let lines: Vec<String> = one_of_each().iter().map(|e| e.to_string()).collect();
        for prefix in [
            "[config] version 1 -> 2: max_members",
            "[ban added] ",
            "[ban removed] ",
            "[member removed] ",
            "[member added] ",
            "[nickname] ",
        ] {
            assert!(
                lines.iter().any(|l| l.starts_with(prefix)),
                "no line starts with {prefix:?}: {lines:#?}"
            );
        }
        assert!(
            lines.iter().any(|l| l.contains("(invited by ")),
            "{lines:#?}"
        );
        assert!(lines.iter().any(|l| l.ends_with("(banned)")), "{lines:#?}");
        assert!(
            lines.iter().all(|l| !l.contains('\u{1b}')),
            "nicknames must be escaped on the terminal: {lines:#?}"
        );
        for event in one_of_each() {
            assert_eq!(event.line(&OutputFormat::Human).unwrap(), event.to_string());
            assert_eq!(
                serde_json::from_str::<Value>(&event.line(&OutputFormat::Json).unwrap()).unwrap(),
                serde_json::to_value(&event).unwrap()
            );
        }
    }

    /// The exact field set of every room event type equals its row in the
    /// README's event reference, so the documentation cannot drift from the
    /// output.
    #[test]
    fn readme_documents_every_room_event_field() {
        let readme = include_str!("../README.md");
        let documented = |ty: &str| -> BTreeSet<String> {
            let row = readme
                .lines()
                .find(|l| l.starts_with(&format!("| `{ty}` |")))
                .unwrap_or_else(|| panic!("README has no reference row for `{ty}`"));
            let fields = row.rsplit('|').nth(1).unwrap();
            let fields = if fields.trim() == "same as `ban_added`" {
                return documented_ban(readme);
            } else {
                fields
            };
            let mut set: BTreeSet<String> = fields
                .split('`')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect();
            set.insert("type".to_string());
            set
        };
        fn documented_ban(readme: &str) -> BTreeSet<String> {
            let row = readme
                .lines()
                .find(|l| l.starts_with("| `ban_added` |"))
                .unwrap();
            let mut set: BTreeSet<String> = row
                .rsplit('|')
                .nth(1)
                .unwrap()
                .split('`')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect();
            set.insert("type".to_string());
            set
        }
        for event in json_of(one_of_each()) {
            let ty = event["type"].as_str().unwrap();
            let emitted: BTreeSet<String> = event.as_object().unwrap().keys().cloned().collect();
            assert_eq!(emitted, documented(ty), "`{ty}`");
        }
    }

    // --- the tracker ------------------------------------------------------------------

    /// The compatibility pin (freenet/river#1178): with the default selection
    /// the tracker emits nothing however much the room changes, and keeps no
    /// baseline.
    #[test]
    fn without_the_flag_nothing_is_emitted() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        room.invite(&alice, &owner);
        let before = room.state.clone();
        room.remove(&alice);
        room.ban(&alice, &owner);
        room.admit_pow(&sk(4));
        room.nick(&owner, 1, "Owner");
        room.configure(|c| c.max_members += 1);
        assert_eq!(room.events(&before, &ALL).len(), 5);

        let mut off = RoomEventTracker::new(&EventSelection::new(&[]));
        let vk = room.owner_vk();
        off.seed(&before, &vk);
        assert!(off.baseline.is_none(), "an unused tracker keeps no state");
        assert!(off.observe(&room.state, &vk, &no_secrets()).is_empty());
        assert!(off.observe(&before, &vk, &no_secrets()).is_empty());
    }

    /// The first state is the baseline: no burst of `member_added` for the
    /// existing roster, whether the stream seeded explicitly or not.
    #[test]
    fn the_starting_roster_is_seeded_silently() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        for (n, t) in [(2, 10), (3, 11)] {
            room.invite(&sk(n), &owner);
            room.say(&sk(n), t);
        }
        let start = room.normalized();
        assert_eq!(
            start.members.members.len(),
            2,
            "the fixture must survive cleanup"
        );
        let vk = room.owner_vk();
        let all = EventSelection::new(&ALL);

        let mut seeded = RoomEventTracker::new(&all);
        seeded.seed(&start, &vk);
        assert!(seeded.observe(&start, &vk, &no_secrets()).is_empty());

        let mut unseeded = RoomEventTracker::new(&all);
        assert!(unseeded.observe(&start, &vk, &no_secrets()).is_empty());

        room.invite(&sk(5), &owner);
        room.say(&sk(5), 12);
        let next = room.normalized();
        assert_eq!(
            types(&json_of(unseeded.observe(&next, &vk, &no_secrets()))),
            ["member_added"]
        );
        assert!(unseeded.observe(&next, &vk, &no_secrets()).is_empty());
    }

    /// Review finding 1 on #1179: an older state (a lagging replica) must
    /// not produce `member_removed` / `ban_removed` and then re-add them.
    #[test]
    fn an_older_state_produces_no_events() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob, carol, dave) = (sk(2), sk(3), sk(4), sk(5));
        room.invite(&alice, &owner);
        room.say(&alice, 10);
        room.nick(&alice, 1, "Alice");
        room.invite(&dave, &owner);
        room.say(&dave, 11);
        let older = room.normalized();
        room.invite(&bob, &owner);
        room.say(&bob, 12);
        room.ban(&dave, &owner);
        room.nick(&alice, 2, "Alicia");
        room.configure(|c| c.max_members += 1);
        let newer = room.normalized();
        assert!(newer
            .members
            .members
            .iter()
            .all(|m| m.member.id() != id(&dave)));
        assert_eq!(newer.bans.0.len(), 1);

        let vk = room.owner_vk();
        let mut tracker = RoomEventTracker::new(&EventSelection::new(&ALL));
        tracker.seed(&newer, &vk);
        assert!(
            tracker.observe(&older, &vk, &no_secrets()).is_empty(),
            "an older state must not read as removals"
        );
        assert!(
            tracker.observe(&newer, &vk, &no_secrets()).is_empty(),
            "and the next current state must not read as re-adds"
        );

        room.invite(&carol, &owner);
        room.say(&carol, 13);
        let events = json_of(tracker.observe(&room.normalized(), &vk, &no_secrets()));
        assert_eq!(types(&events), ["member_added"]);
        assert_eq!(events[0]["member_verifying_key"], vk58(&carol));

        // Without the merge the same pair WOULD report removals: the test
        // exercises the case the merge exists for.
        let raw = room_events(
            &newer,
            &older,
            &vk,
            &no_secrets(),
            &EventSelection::new(&ALL),
        );
        assert!(!raw.is_empty());
    }

    // --- genuine changes through the tracker (review of #1179) ----------------------

    /// A tracker seeded with the room as the network holds it, fed each
    /// following state the same way.
    struct Live {
        room: Room,
        tracker: RoomEventTracker,
    }

    impl Live {
        fn start(room: Room) -> Self {
            let mut tracker = RoomEventTracker::new(&EventSelection::new(&ALL));
            tracker.seed(&room.normalized(), &room.owner_vk());
            Live { room, tracker }
        }

        /// Observe the room's current state: the events, after checking that
        /// observing the same state again reports nothing.
        fn step(&mut self) -> Vec<Value> {
            let state = self.room.normalized();
            let vk = self.room.owner_vk();
            let events = json_of(self.tracker.observe(&state, &vk, &no_secrets()));
            assert!(
                self.tracker.observe(&state, &vk, &no_secrets()).is_empty(),
                "a repeated state must report nothing"
            );
            events
        }
    }

    fn member_event<'a>(events: &'a [Value], ty: &str, k: &SigningKey) -> &'a Value {
        events
            .iter()
            .find(|e| e["type"] == ty && e["member_verifying_key"] == vk58(k))
            .unwrap_or_else(|| panic!("no {ty} for {}: {events:#?}", id(k)))
    }

    #[test]
    fn tracker_reports_an_inactivity_prune() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        room.configure(|c| c.max_recent_messages = 4);
        room.invite(&alice, &owner);
        room.say(&alice, 10);
        room.say(&owner, 11);
        let mut live = Live::start(room);
        for t in 12..16 {
            live.room.say(&owner, t);
        }
        let events = live.step();
        assert_eq!(types(&events), ["member_removed"], "{events:#?}");
        assert_eq!(
            member_event(&events, "member_removed", &alice)["reason"],
            "pruned"
        );
    }

    #[test]
    fn tracker_reports_a_member_cap_prune() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.invite(&sk(2), &owner);
        room.say(&sk(2), 10);
        room.invite(&sk(3), &owner);
        room.say(&sk(3), 11);
        let mut live = Live::start(room);
        live.room.configure(|c| c.max_members = 1);
        let events = live.step();
        assert_eq!(
            types(&events),
            ["config_changed", "member_removed"],
            "{events:#?}"
        );
        assert_eq!(events[1]["reason"], "pruned");
    }

    #[test]
    fn tracker_reports_a_provisional_push_out() {
        let mut room = Room::new();
        room.open(1);
        let (p1, p2) = (sk(6), sk(7));
        room.admit_pow(&p1);
        room.say(&p1, 10);
        let mut live = Live::start(room);
        assert_eq!(live.room.normalized().provisional.entries.len(), 1);
        live.room.admit_pow(&p2);
        live.room.say(&p2, 11);
        let events = live.step();
        assert_eq!(
            types(&events),
            ["member_removed", "member_added"],
            "{events:#?}"
        );
        let gone = member_event(&events, "member_removed", &p1);
        assert_eq!(gone["provisional"], true);
        assert_eq!(gone["reason"], "pruned");
        assert_eq!(
            member_event(&events, "member_added", &p2)["how"],
            "proof_of_work"
        );
    }

    #[test]
    fn tracker_reports_a_ban_removing_a_subtree() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.say(&alice, 10);
        room.invite(&bob, &alice);
        room.say(&bob, 11);
        let mut live = Live::start(room);
        live.room.ban(&alice, &owner);
        let events = live.step();
        assert_eq!(
            types(&events),
            ["ban_added", "member_removed", "member_removed"],
            "{events:#?}"
        );
        assert_eq!(events[0]["effective"], true);
        for k in [&alice, &bob] {
            assert_eq!(
                member_event(&events, "member_removed", k)["reason"],
                "banned"
            );
        }
    }

    #[test]
    fn tracker_reports_a_mutual_ban() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.say(&alice, 10);
        room.invite(&bob, &owner);
        room.say(&bob, 11);
        let mut grant = MemberInfo::new_public(id(&owner), 1, "Owner".into());
        grant.deputies = vec![id(&alice), id(&bob)];
        room.info(&owner, grant);
        let mut live = Live::start(room);
        live.room.ban(&bob, &alice);
        live.room.ban(&alice, &bob);
        let events = live.step();
        assert_eq!(
            types(&events),
            ["ban_added", "ban_added", "member_removed", "member_removed"],
            "{events:#?}"
        );
        assert!(events[..2].iter().all(|b| b["effective"] == true));
        for k in [&alice, &bob] {
            assert_eq!(
                member_event(&events, "member_removed", k)["reason"],
                "banned"
            );
        }
    }

    #[test]
    fn tracker_reports_a_ban_cap_eviction() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.configure(|c| c.max_user_bans = 1);
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.say(&alice, 10);
        room.invite(&bob, &owner);
        room.say(&bob, 11);
        room.ban_at(id(&alice), &owner, 100);
        let mut live = Live::start(room);
        assert_eq!(live.room.normalized().bans.0.len(), 1);
        live.room.ban_at(id(&bob), &owner, 200);
        let events = live.step();
        let bans: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "ban_added" || e["type"] == "ban_removed")
            .map(|e| {
                (
                    e["type"].as_str().unwrap(),
                    e["banned_member"].as_str().unwrap(),
                )
            })
            .collect();
        let (a, b) = (id(&alice).to_string(), id(&bob).to_string());
        assert_eq!(
            bans,
            [("ban_added", b.as_str()), ("ban_removed", a.as_str())],
            "{events:#?}"
        );
        assert_eq!(
            member_event(&events, "member_removed", &bob)["reason"],
            "banned"
        );
    }

    #[test]
    fn tracker_reports_a_nickname_change() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let alice = sk(2);
        room.invite(&alice, &owner);
        room.say(&alice, 10);
        room.nick(&alice, 1, "Alice");
        let mut live = Live::start(room);
        live.room.nick(&alice, 2, "Alicia");
        let events = live.step();
        assert_eq!(types(&events), ["nickname_changed"], "{events:#?}");
        assert_eq!(events[0]["previous_nickname"], "Alice");
        assert_eq!(events[0]["nickname"], "Alicia");
    }

    #[test]
    fn tracker_reports_a_config_change() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.invite(&sk(2), &owner);
        room.say(&sk(2), 10);
        let mut live = Live::start(room);
        live.room.configure(|c| c.max_message_size += 1);
        let events = live.step();
        assert_eq!(types(&events), ["config_changed"], "{events:#?}");
        assert_eq!(events[0]["changed"], json!(["max_message_size"]));
    }

    #[test]
    fn tracker_reports_a_sponsorship() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.open(4);
        let (alice, carol) = (sk(2), sk(4));
        room.invite(&alice, &owner);
        room.say(&alice, 10);
        room.admit_pow(&carol);
        room.say(&carol, 11);
        let mut live = Live::start(room);
        assert_eq!(live.room.normalized().provisional.entries.len(), 1);
        live.room.invite(&carol, &alice);
        let normalized = live.room.normalized();
        assert!(
            normalized.provisional.entries.is_empty(),
            "cleanup drops the entry"
        );
        let events = live.step();
        assert_eq!(types(&events), ["member_added"], "{events:#?}");
        assert_eq!(events[0]["how"], "sponsored");
        assert_eq!(events[0]["invited_by"], id(&alice).to_string());
    }

    /// Review of #1179, Must Fix 1: the owner lowering a cap below what the
    /// room held made the merge refuse the old baseline, and the tracker went
    /// silent for the rest of the run.
    #[test]
    fn tracker_survives_a_lowered_ban_cap() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.configure(|c| c.max_user_bans = 200);
        for n in 0..150u64 {
            let k = SigningKey::from_bytes(&{
                let mut b = [9u8; 32];
                b[..8].copy_from_slice(&n.to_le_bytes());
                b
            });
            room.ban_at(id(&k), &owner, 100 + n);
        }
        room.invite(&sk(2), &owner);
        room.say(&sk(2), 10);
        let mut live = Live::start(room);
        let held = live.room.normalized().bans.0.len();
        assert!(
            held > 100,
            "the fixture must hold more than 100 bans: {held}"
        );

        live.room.configure(|c| c.max_user_bans = 5);
        let events = live.step();
        assert_eq!(types(&events)[0], "config_changed");
        let removed = events.iter().filter(|e| e["type"] == "ban_removed").count();
        assert_eq!(removed, held - 5, "{:?}", types(&events));

        // And the stream keeps reporting afterwards.
        live.room.invite(&sk(3), &owner);
        live.room.say(&sk(3), 11);
        assert_eq!(types(&live.step()), ["member_added"]);
    }

    /// The same with `max_members` lowered in a room of more than 1000
    /// members (the merge's work bound for members is 1000).
    #[test]
    fn tracker_survives_a_lowered_member_cap() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.configure(|c| {
            c.max_members = 2000;
            c.max_recent_messages = 2000;
        });
        let key = |n: u64| {
            let mut b = [7u8; 32];
            b[..8].copy_from_slice(&n.to_le_bytes());
            SigningKey::from_bytes(&b)
        };
        for n in 0..1100u64 {
            room.invite(&key(n), &owner);
            room.say(&key(n), 10 + n);
        }
        let mut live = Live::start(room);
        let held = live.room.normalized().members.members.len();
        assert!(
            held > 1000,
            "the fixture must hold more than 1000 members: {held}"
        );

        live.room.configure(|c| c.max_members = 10);
        let events = live.step();
        assert_eq!(types(&events)[0], "config_changed");
        let removed = events
            .iter()
            .filter(|e| e["type"] == "member_removed")
            .inspect(|e| assert_eq!(e["reason"], "pruned"))
            .count();
        assert_eq!(removed, held - 10);

        let kept = live.room.normalized().members.members[0].member.member_vk;
        let target = (0..1100u64)
            .map(key)
            .find(|k| k.verifying_key() == kept)
            .unwrap();
        live.room.ban(&target, &owner);
        // The stream keeps reporting afterwards: the ban, and the member who
        // moves into the slot it frees under the cap of 10.
        let events = live.step();
        assert_eq!(
            types(&events),
            ["ban_added", "member_removed", "member_added"],
            "{events:#?}"
        );
        assert_eq!(
            member_event(&events, "member_removed", &target)["reason"],
            "banned"
        );
    }

    /// A provisional entry named by a MEMBER ban (cleanup P2) is reported as
    /// banned, not pruned.
    #[test]
    fn tracker_reports_a_provisional_member_removed_by_a_member_ban_as_banned() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.open(4);
        let carol = sk(4);
        room.admit_pow(&carol);
        room.say(&carol, 10);
        let mut live = Live::start(room);
        assert_eq!(live.room.normalized().provisional.entries.len(), 1);
        live.room.ban(&carol, &owner);
        let events = live.step();
        assert_eq!(
            types(&events),
            ["ban_added", "member_removed"],
            "{events:#?}"
        );
        let gone = member_event(&events, "member_removed", &carol);
        assert_eq!(gone["provisional"], true);
        assert_eq!(gone["reason"], "banned");
    }

    /// Review of #1179 at c016413: a merge is refused only for a stale
    /// replica from before the owner lowered a cap. The tracker keeps its
    /// baseline, so the stale state reports nothing and the current state,
    /// read again, reports nothing either.
    #[test]
    fn a_stale_state_from_before_a_lowered_cap_is_ignored() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.configure(|c| c.max_user_bans = 200);
        for n in 0..150u64 {
            let k = SigningKey::from_bytes(&{
                let mut b = [9u8; 32];
                b[..8].copy_from_slice(&n.to_le_bytes());
                b
            });
            room.ban_at(id(&k), &owner, 100 + n);
        }
        room.invite(&sk(2), &owner);
        room.say(&sk(2), 10);
        let before = room.normalized();
        assert!(before.bans.0.len() > 100);
        room.configure(|c| c.max_user_bans = 5);
        let current = room.normalized();
        let vk = room.owner_vk();

        let mut tracker = RoomEventTracker::new(&EventSelection::new(&ALL));
        tracker.seed(&current, &vk);
        let baseline = tracker.baseline.clone();
        assert!(
            tracker.observe(&before, &vk, &no_secrets()).is_empty(),
            "a stale replica reports nothing"
        );
        assert_eq!(tracker.baseline, baseline, "and leaves the baseline alone");
        assert!(
            tracker.observe(&current, &vk, &no_secrets()).is_empty(),
            "the current state again reports nothing"
        );
    }
}
