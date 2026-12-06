//! Event selection for `message stream` / `room events` (freenet/river#1178),
//! and the event kinds found by comparing whole room states: members, bans,
//! nicknames and configuration.
//!
//! The message kinds (`messages`, `reactions`, `deletes`) are tracked by the
//! stream loops in `api.rs`, which keep per-message state across polls. This
//! module decides which kinds are printed ([`EventSelection`]) and produces
//! the state-diff kinds ([`RoomEventTracker`]).
//!
//! **Compatibility.** With no `--events` flag the selection is exactly the
//! three message kinds that existed before this module, and the output is
//! byte-identical to before. River Moderator rejects unknown event `type`
//! values and nova installs new riverctl releases automatically, so the
//! default must never grow.
//!
//! **Adding a state-diff kind** takes four small pieces: a
//! [`StreamEventKind`] variant, a function `fn(&Diff) -> Vec<StateEvent>`, a
//! row in [`STATE_DIFFS`], and its row in the README's event reference.
//! `every_kind_is_a_message_kind_or_in_the_diff_table` fails if the table row
//! is forgotten.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;

use anyhow::Result;
use clap::ValueEnum;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::configuration::Configuration;
use river_core::room_state::member::MemberId;
use river_core::room_state::provisional::AdmissionEvidence;
use river_core::ChatRoomStateV1;
use serde_json::{json, Value};

use crate::deputies::display_nickname;
use crate::output::OutputFormat;

/// A kind of stream event, as named on the command line
/// (`--events members,bans`).
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StreamEventKind {
    /// `message` and `edit` (default).
    Messages,
    /// `reaction` (default).
    Reactions,
    /// `delete` (default).
    Deletes,
    /// `member_added` and `member_removed`.
    Members,
    /// `ban_added` and `ban_removed`.
    Bans,
    /// `nickname_changed`.
    Nicknames,
    /// `config_changed`.
    Config,
    /// Every kind, including kinds added in later releases.
    All,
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
}

/// One state-diff event: the JSON object and the human-readable line for it,
/// built together so a new kind cannot have one without the other.
pub struct StateEvent {
    pub json: Value,
    pub human: String,
}

impl StateEvent {
    pub fn line(&self, format: &OutputFormat) -> Result<String> {
        Ok(match format {
            OutputFormat::Json => serde_json::to_string(&self.json)?,
            OutputFormat::Human => self.human.clone(),
        })
    }
}

/// Two consecutive room states and what every state-diff kind needs to
/// compare them.
pub struct Diff<'a> {
    pub prev: &'a ChatRoomStateV1,
    pub cur: &'a ChatRoomStateV1,
    pub room_owner_key: &'a VerifyingKey,
    pub secrets: &'a HashMap<u32, [u8; 32]>,
    /// The room's owner key in base58: every event's `room` field.
    pub room: String,
    prev_present: Presence,
    cur_present: Presence,
}

impl<'a> Diff<'a> {
    pub fn new(
        prev: &'a ChatRoomStateV1,
        cur: &'a ChatRoomStateV1,
        room_owner_key: &'a VerifyingKey,
        secrets: &'a HashMap<u32, [u8; 32]>,
    ) -> Self {
        Self {
            prev,
            cur,
            room_owner_key,
            secrets,
            room: b58(room_owner_key),
            prev_present: Presence::of(prev),
            cur_present: Presence::of(cur),
        }
    }

    /// The full key of `id` as a JSON string, looked up in the current state
    /// and then the previous one; `null` if neither holds it.
    fn key_json(&self, id: MemberId) -> Value {
        key_of(&[self.cur, self.prev], self.room_owner_key, id)
            .map(|vk| Value::String(b58(&vk)))
            .unwrap_or(Value::Null)
    }

    fn nickname(&self, state: &ChatRoomStateV1, id: MemberId) -> Option<String> {
        nickname(state, id, self.secrets)
    }
}

/// A state-diff event kind: the events it reports between two room states.
pub type StateDiff = fn(&Diff<'_>) -> Vec<StateEvent>;

/// Every kind found by comparing whole room states, in the order its events
/// are printed within one update.
pub const STATE_DIFFS: &[(StreamEventKind, StateDiff)] = &[
    (StreamEventKind::Config, config_events),
    (StreamEventKind::Bans, ban_events),
    (StreamEventKind::Members, member_events),
    (StreamEventKind::Nicknames, nickname_events),
];

/// Every selected state-diff event between `prev` and `cur`, in
/// [`STATE_DIFFS`] order.
pub fn room_events(
    prev: &ChatRoomStateV1,
    cur: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
    selection: &EventSelection,
) -> Vec<StateEvent> {
    let diff = Diff::new(prev, cur, room_owner_key, secrets);
    STATE_DIFFS
        .iter()
        .filter(|(kind, _)| selection.contains(*kind))
        .flat_map(|(_, events)| events(&diff))
        .collect()
}

/// Tracks the previous room state of a stream and turns each new state into
/// the selected state-diff events.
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

    /// Whether any state-diff kind is selected. When not (the default), the
    /// tracker keeps no state and prints nothing.
    pub fn is_enabled(&self) -> bool {
        STATE_DIFFS
            .iter()
            .any(|(kind, _)| self.selection.contains(*kind))
    }

    /// Record `state` as the baseline without emitting anything, the same way
    /// a stream seeds its seen-message set: the room as it is at start is not
    /// reported.
    pub fn seed(&mut self, state: &ChatRoomStateV1) {
        if self.is_enabled() {
            self.baseline = Some(state.clone());
        }
    }

    /// The events between the baseline and `state`, after which `state` is
    /// the baseline. With no baseline yet this seeds and returns nothing.
    pub fn observe(
        &mut self,
        state: &ChatRoomStateV1,
        room_owner_key: &VerifyingKey,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Vec<StateEvent> {
        if !self.is_enabled() {
            return Vec::new();
        }
        match self.baseline.replace(state.clone()) {
            None => Vec::new(),
            Some(prev) => room_events(&prev, state, room_owner_key, secrets, &self.selection),
        }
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

// --- shared lookups ------------------------------------------------------------

fn b58(vk: &VerifyingKey) -> String {
    bs58::encode(vk.as_bytes()).into_string()
}

/// Who is in the room in `state`: full members and proof-of-work admitted
/// provisional entries. The owner is in neither list.
struct Presence {
    /// Full members: key and inviter.
    members: BTreeMap<MemberId, (VerifyingKey, MemberId)>,
    /// Provisional entries with an unambiguous key, not shadowed by a member.
    provisional: BTreeMap<MemberId, VerifyingKey>,
}

impl Presence {
    fn of(state: &ChatRoomStateV1) -> Self {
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
        Self {
            members,
            provisional,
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

/// The member's nickname as the stream shows it elsewhere, decrypted with
/// `secrets` where possible. Raw: JSON escaping makes it safe, and human
/// lines escape it with `display_nickname`.
fn nickname(
    state: &ChatRoomStateV1,
    id: MemberId,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<String> {
    state.member_info.canonical(id).map(|info| {
        crate::api::unseal_nickname_display(&info.member_info.preferred_nickname, secrets)
    })
}

/// `id`, followed by its escaped nickname when there is one.
fn who(id: MemberId, nickname: &Option<String>) -> String {
    match nickname {
        Some(n) => format!("{id} ({})", display_nickname(n)),
        None => id.to_string(),
    }
}

// --- the state-diff kinds --------------------------------------------------------

/// `config_changed`: the owner re-signed the configuration with different
/// contents.
fn config_events(d: &Diff<'_>) -> Vec<StateEvent> {
    let (p, c) = (
        &d.prev.configuration.configuration,
        &d.cur.configuration.configuration,
    );
    let changed = changed_config_fields(p, c);
    if changed.is_empty() {
        return Vec::new();
    }
    vec![StateEvent {
        human: format!(
            "[config] version {} -> {}: {}",
            p.configuration_version,
            c.configuration_version,
            changed.join(", ")
        ),
        json: json!({
            "type": "config_changed",
            "room": d.room,
            "configuration_version": c.configuration_version,
            "previous_configuration_version": p.configuration_version,
            "changed": changed,
        }),
    }]
}

/// The names of the configuration fields that differ, in declaration order.
/// `display` is reported as `name` and `description`.
fn changed_config_fields(p: &Configuration, c: &Configuration) -> Vec<&'static str> {
    let mut changed = Vec::new();
    let mut check = |differs: bool, name: &'static str| {
        if differs {
            changed.push(name);
        }
    };
    check(p.privacy_mode != c.privacy_mode, "privacy_mode");
    check(p.display.name != c.display.name, "name");
    check(
        p.display.description != c.display.description,
        "description",
    );
    check(
        p.max_recent_messages != c.max_recent_messages,
        "max_recent_messages",
    );
    check(p.max_user_bans != c.max_user_bans, "max_user_bans");
    check(p.max_message_size != c.max_message_size, "max_message_size");
    check(
        p.max_nickname_size != c.max_nickname_size,
        "max_nickname_size",
    );
    check(p.max_members != c.max_members, "max_members");
    check(p.max_room_name != c.max_room_name, "max_room_name");
    check(
        p.max_room_description != c.max_room_description,
        "max_room_description",
    );
    check(
        p.max_direct_messages != c.max_direct_messages,
        "max_direct_messages",
    );
    check(p.public_admission != c.public_admission, "public_admission");
    // Anything else (a bare version bump, or a field added to `Configuration`
    // after this list was written) still counts as a change.
    if changed.is_empty() && p != c {
        changed.push("other");
    }
    changed
}

/// `ban_added` and `ban_removed`, for member bans and provisional bans.
fn ban_events(d: &Diff<'_>) -> Vec<StateEvent> {
    let (prev, cur) = (ban_records(d.prev), ban_records(d.cur));
    let added = cur
        .iter()
        .filter(|(id, _)| !prev.contains_key(*id))
        .map(|(id, ban)| ban.event("ban_added", id, d));
    let removed = prev
        .iter()
        .filter(|(id, _)| !cur.contains_key(*id))
        .map(|(id, ban)| ban.event("ban_removed", id, d));
    added.chain(removed).collect()
}

/// A ban, from either list, reduced to what an event reports.
struct BanRecord {
    banned_member: MemberId,
    banned_by: MemberId,
    banned_at: river_core::SignedTime,
    provisional: bool,
}

impl BanRecord {
    fn event(&self, kind: &str, ban_id: &str, d: &Diff<'_>) -> StateEvent {
        let verb = if kind == "ban_added" {
            "[ban added]"
        } else {
            "[ban removed]"
        };
        StateEvent {
            human: format!("{verb} {} by {}", self.banned_member, self.banned_by),
            json: json!({
                "type": kind,
                "room": d.room,
                "ban_id": ban_id,
                "banned_member": self.banned_member.to_string(),
                "banned_member_verifying_key": d.key_json(self.banned_member),
                "banned_by": self.banned_by.to_string(),
                "banned_by_verifying_key": d.key_json(self.banned_by),
                "banned_at": crate::signed_time::utc_datetime(self.banned_at).to_rfc3339(),
                "provisional": self.provisional,
            }),
        }
    }
}

/// Every ban in `state`, member bans and provisional bans, keyed by an opaque
/// id: the member ban's id (a decimal integer) or the provisional ban's
/// digest (32 hex digits, prefixed `p`).
fn ban_records(state: &ChatRoomStateV1) -> BTreeMap<String, BanRecord> {
    let mut out = BTreeMap::new();
    for ban in &state.bans.0 {
        out.insert(
            ban.id().0 .0.to_string(),
            BanRecord {
                banned_member: ban.ban.banned_user,
                banned_by: ban.banned_by,
                banned_at: ban.ban.banned_at,
                provisional: false,
            },
        );
    }
    for ban in &state.provisional.bans {
        let digest = river_core::room_state::provisional::ban_digest(ban);
        let hex: String = digest.0.iter().map(|b| format!("{b:02x}")).collect();
        out.insert(
            format!("p{hex}"),
            BanRecord {
                banned_member: ban.ban.target,
                banned_by: ban.ban.banned_by,
                banned_at: ban.ban.banned_at,
                provisional: true,
            },
        );
    }
    out
}

/// `member_removed` then `member_added`. A provisional entry that becomes a
/// full member is one `member_added` with `how: "sponsored"`, not a removal.
fn member_events(d: &Diff<'_>) -> Vec<StateEvent> {
    let (prev, cur) = (&d.prev_present, &d.cur_present);
    let banned: BTreeSet<MemberId> = ban_records(d.cur)
        .into_values()
        .map(|b| b.banned_member)
        .collect();
    let mut events = Vec::new();

    for id in prev.ids() {
        if cur.contains(&id) {
            continue;
        }
        let (vk, provisional) = match prev.members.get(&id) {
            Some((vk, _)) => (*vk, false),
            None => (prev.provisional[&id], true),
        };
        let reason = if banned.contains(&id) {
            "banned"
        } else {
            "pruned"
        };
        let nickname = d.nickname(d.prev, id);
        events.push(StateEvent {
            human: format!("[member removed] {} ({reason})", who(id, &nickname)),
            json: json!({
                "type": "member_removed",
                "room": d.room,
                "member": id.to_string(),
                "member_verifying_key": b58(&vk),
                "nickname": nickname,
                "provisional": provisional,
                "reason": reason,
            }),
        });
    }

    for (id, vk) in &cur.provisional {
        if prev.contains(id) {
            continue;
        }
        let how = match d
            .cur
            .provisional
            .entries
            .iter()
            .find(|e| e.member_id() == *id)
            .map(|e| &e.provisional.evidence)
        {
            Some(AdmissionEvidence::Pow { .. }) | None => "proof_of_work",
        };
        let nickname = d.nickname(d.cur, *id);
        events.push(StateEvent {
            human: format!(
                "[member added] {} (provisional, proof of work)",
                who(*id, &nickname)
            ),
            json: json!({
                "type": "member_added",
                "room": d.room,
                "member": id.to_string(),
                "member_verifying_key": b58(vk),
                "nickname": nickname,
                "how": how,
                "provisional": true,
                "invited_by": Value::Null,
                "invited_by_verifying_key": Value::Null,
            }),
        });
    }

    for (id, (vk, inviter)) in &cur.members {
        let how = if prev.members.contains_key(id) {
            continue;
        } else if prev.provisional.contains_key(id) {
            "sponsored"
        } else {
            "invited"
        };
        let nickname = d.nickname(d.cur, *id);
        events.push(StateEvent {
            human: format!(
                "[member added] {} ({how} by {inviter})",
                who(*id, &nickname)
            ),
            json: json!({
                "type": "member_added",
                "room": d.room,
                "member": id.to_string(),
                "member_verifying_key": b58(vk),
                "nickname": nickname,
                "how": how,
                "provisional": false,
                "invited_by": inviter.to_string(),
                "invited_by_verifying_key": d.key_json(*inviter),
            }),
        });
    }
    events
}

/// `nickname_changed`, for the owner and for members present in both states.
/// A new member's nickname rides on `member_added` instead, and a record that
/// disappears is not a rename.
fn nickname_events(d: &Diff<'_>) -> Vec<StateEvent> {
    let mut ids: BTreeSet<MemberId> = d
        .cur_present
        .ids()
        .into_iter()
        .filter(|id| d.prev_present.contains(id))
        .collect();
    ids.insert(MemberId::from(d.room_owner_key));
    ids.into_iter()
        .filter_map(|id| {
            let (old, new) = (d.nickname(d.prev, id), d.nickname(d.cur, id));
            let shown = new.as_deref()?;
            if old == new {
                return None;
            }
            Some(StateEvent {
                human: format!(
                    "[nickname] {id}: {} -> {}",
                    old.as_deref()
                        .map(display_nickname)
                        .unwrap_or_else(|| "(none)".to_string()),
                    display_nickname(shown),
                ),
                json: json!({
                    "type": "nickname_changed",
                    "room": d.room,
                    "member": id.to_string(),
                    "member_verifying_key": d.key_json(id),
                    "previous_nickname": old,
                    "nickname": new,
                }),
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
    use river_core::room_state::provisional::{
        AuthorizedProvisionalBan, AuthorizedProvisionalMember, ProvisionalBan, ProvisionalMember,
    };
    use std::time::{Duration, SystemTime};

    const ALL: [StreamEventKind; 4] = [
        StreamEventKind::Members,
        StreamEventKind::Bans,
        StreamEventKind::Nicknames,
        StreamEventKind::Config,
    ];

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

        fn nick(&mut self, member: &SigningKey, version: u32, name: &str) {
            let mid = id(member);
            self.state
                .member_info
                .member_info
                .retain(|i| i.member_info.member_id != mid);
            self.state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new(
                    MemberInfo::new_public(mid, version, name.to_string()),
                    &self.owner,
                ));
        }

        fn ban(&mut self, target: &SigningKey, by: &SigningKey) {
            self.state.bans.0.push(AuthorizedUserBan::new(
                UserBan {
                    owner_member_id: id(&self.owner),
                    banned_at: at(1_000),
                    banned_user: id(target),
                },
                id(by),
                by,
            ));
        }

        fn events(&self, prev: &ChatRoomStateV1, kinds: &[StreamEventKind]) -> Vec<Value> {
            room_events(
                prev,
                &self.state,
                &self.owner_vk(),
                &HashMap::new(),
                &EventSelection::new(kinds),
            )
            .into_iter()
            .map(|e| e.json)
            .collect()
        }
    }

    fn json_of(events: Vec<StateEvent>) -> Vec<Value> {
        events.into_iter().map(|e| e.json).collect()
    }

    fn types(events: &[Value]) -> Vec<&str> {
        events.iter().map(|e| e["type"].as_str().unwrap()).collect()
    }

    #[test]
    fn invited_member_is_added_with_the_inviters_full_key() {
        let mut room = Room::new();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &room.owner.clone());
        let prev = room.state.clone();
        room.invite(&bob, &alice);
        room.nick(&bob, 1, "Bob");

        let events = room.events(&prev, &ALL);
        assert_eq!(
            events,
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
        let alice = sk(2);
        room.invite(&alice, &room.owner.clone());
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
        assert_eq!(e["member"], id(&carol).to_string());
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
        let e = &events[0];
        assert_eq!(e["how"], "sponsored");
        assert_eq!(e["provisional"], false);
        assert_eq!(e["invited_by"], id(&alice).to_string());
        assert_eq!(e["invited_by_verifying_key"], vk58(&alice));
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
        let mut removed: Vec<_> = events
            .iter()
            .map(|e| {
                assert_eq!(e["type"], "member_removed");
                assert_eq!(e["provisional"], false);
                (
                    e["member_verifying_key"].as_str().unwrap().to_string(),
                    e["reason"].as_str().unwrap().to_string(),
                    e["nickname"].to_string(),
                )
            })
            .collect();
        removed.sort();
        let mut want = vec![
            (
                vk58(&alice),
                "pruned".to_string(),
                json!("Alice").to_string(),
            ),
            (vk58(&bob), "banned".to_string(), "null".to_string()),
        ];
        want.sort();
        assert_eq!(removed, want);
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
    fn banned_member_key_resolves_from_ban_evidence() {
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
        assert!(events[0]["ban_id"].as_str().unwrap().starts_with('p'));
        assert_eq!(events[0]["banned_member_verifying_key"], vk58(&carol));
        assert_eq!(events[0]["banned_by_verifying_key"], vk58(&owner));
        assert_eq!(events[1]["reason"], "banned");
        assert_eq!(events[1]["provisional"], true);
    }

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
        assert!(events.iter().all(|e| e["room"] == b58(&room.owner_vk())));
        assert_eq!(events.len(), 2);
        let alice_event = events
            .iter()
            .find(|e| e["member"] == id(&alice).to_string())
            .unwrap();
        assert_eq!(alice_event["previous_nickname"], "Alice");
        assert_eq!(alice_event["nickname"], "Alicia");
        let owner_event = events
            .iter()
            .find(|e| e["member"] == id(&owner).to_string())
            .unwrap();
        assert_eq!(owner_event["previous_nickname"], Value::Null);
        assert_eq!(owner_event["member_verifying_key"], vk58(&owner));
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

    #[test]
    fn config_changed_names_the_fields() {
        let mut room = Room::new();
        let prev = room.state.clone();
        let mut c = room.state.configuration.configuration.clone();
        c.configuration_version += 1;
        c.max_members += 10;
        c.display =
            river_core::room_state::privacy::RoomDisplayMetadata::public("New".into(), None);
        room.state.configuration = AuthorizedConfigurationV1::new(c, &room.owner);

        let events = room.events(&prev, &ALL);
        assert_eq!(
            events,
            vec![json!({
                "type": "config_changed",
                "room": b58(&room.owner_vk()),
                "configuration_version": prev.configuration.configuration.configuration_version + 1,
                "previous_configuration_version": prev.configuration.configuration.configuration_version,
                "changed": ["name", "max_members"],
            })]
        );

        // A bare version bump is still reported.
        let bumped = room.state.clone();
        let mut c = room.state.configuration.configuration.clone();
        c.configuration_version += 1;
        room.state.configuration = AuthorizedConfigurationV1::new(c, &room.owner);
        assert_eq!(
            room.events(&bumped, &[StreamEventKind::Config])[0]["changed"],
            json!(["other"])
        );
    }

    #[test]
    fn only_the_requested_kinds_are_emitted() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let (alice, bob) = (sk(2), sk(3));
        room.invite(&alice, &owner);
        room.nick(&alice, 1, "Alice");
        let prev = room.state.clone();
        room.invite(&bob, &owner);
        room.ban(&alice, &owner);
        room.remove(&alice);
        let mut c = room.state.configuration.configuration.clone();
        c.configuration_version += 1;
        room.state.configuration = AuthorizedConfigurationV1::new(c, &owner);

        for (kind, want) in [
            (
                StreamEventKind::Members,
                vec!["member_removed", "member_added"],
            ),
            (StreamEventKind::Bans, vec!["ban_added"]),
            (StreamEventKind::Nicknames, vec![]),
            (StreamEventKind::Config, vec!["config_changed"]),
        ] {
            assert_eq!(types(&room.events(&prev, &[kind])), want, "{kind:?}");
        }
        assert_eq!(
            types(&room.events(&prev, &ALL)),
            [
                "config_changed",
                "ban_added",
                "member_removed",
                "member_added"
            ]
        );
    }

    /// The compatibility pin (freenet/river#1178): without `--events` the
    /// tracker must emit nothing however much the room changes, and must not
    /// even keep a baseline. River Moderator rejects unknown event types, so a
    /// line here would break it on an automatic riverctl upgrade.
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
        let mut c = room.state.configuration.configuration.clone();
        c.configuration_version += 1;
        room.state.configuration = AuthorizedConfigurationV1::new(c, &owner);
        // The pair really does differ in every kind.
        assert_eq!(
            types(&room.events(&before, &ALL)),
            [
                "config_changed",
                "ban_added",
                "member_removed",
                "member_added",
                "nickname_changed"
            ]
        );

        let mut off = RoomEventTracker::new(&EventSelection::new(&[]));
        assert!(!off.is_enabled());
        off.seed(&before);
        assert!(off.baseline.is_none(), "an unused tracker keeps no state");
        assert!(off
            .observe(&room.state, &room.owner_vk(), &HashMap::new())
            .is_empty());
        assert!(off
            .observe(&before, &room.owner_vk(), &HashMap::new())
            .is_empty());
    }

    /// The first state is the baseline: no burst of `member_added` for the
    /// existing roster, whether the stream seeded explicitly or not.
    #[test]
    fn the_starting_roster_is_seeded_silently() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        room.invite(&sk(2), &owner);
        room.invite(&sk(3), &owner);
        let vk = room.owner_vk();
        let secrets = HashMap::new();

        let mut seeded = RoomEventTracker::new(&EventSelection::new(&ALL));
        seeded.seed(&room.state);
        assert!(seeded.observe(&room.state, &vk, &secrets).is_empty());

        let mut unseeded = RoomEventTracker::new(&EventSelection::new(&ALL));
        assert!(unseeded.observe(&room.state, &vk, &secrets).is_empty());

        // After the baseline, a change is reported once.
        room.invite(&sk(5), &owner);
        assert_eq!(
            types(&json_of(unseeded.observe(&room.state, &vk, &secrets))),
            ["member_added"]
        );
        assert!(unseeded.observe(&room.state, &vk, &secrets).is_empty());
    }

    #[test]
    fn human_lines_name_the_event_and_escape_nicknames() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let prev = room.state.clone();
        room.invite(&sk(2), &owner);
        room.nick(&sk(2), 1, "Al\u{1b}ice");
        let events = room_events(
            &prev,
            &room.state,
            &room.owner_vk(),
            &HashMap::new(),
            &EventSelection::new(&ALL),
        );
        let line = events[0].line(&OutputFormat::Human).unwrap();
        assert!(line.starts_with("[member added] "), "{line}");
        assert!(line.contains("invited by"), "{line}");
        assert!(
            !line.contains('\u{1b}'),
            "a nickname must be escaped on the terminal: {line}"
        );
        let json_line = events[0].line(&OutputFormat::Json).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json_line).unwrap(),
            events[0].json
        );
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
        let all = EventSelection::new(&[StreamEventKind::All]);
        for kind in StreamEventKind::value_variants() {
            assert_eq!(all.contains(*kind), *kind != StreamEventKind::All);
        }
        let members = EventSelection::new(&[StreamEventKind::Members]);
        assert!(members.contains(StreamEventKind::Members));
        assert!(!members.contains(StreamEventKind::Messages));
    }

    /// Adding a state-diff kind must include its row in `STATE_DIFFS`, or the
    /// flag would accept it and silently print nothing.
    #[test]
    fn every_kind_is_a_message_kind_or_in_the_diff_table() {
        for kind in StreamEventKind::value_variants() {
            let rows = STATE_DIFFS.iter().filter(|(k, _)| k == kind).count();
            let expected =
                usize::from(!DEFAULT_KINDS.contains(kind) && *kind != StreamEventKind::All);
            assert_eq!(rows, expected, "{kind:?}");
        }
    }
}
