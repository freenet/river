//! Opt-in room events for `message stream` (freenet/river#1178): membership,
//! bans, nicknames and configuration, found by diffing each new room state
//! against the previous one.
//!
//! These events are emitted ONLY when the caller names them with
//! `--events`. River Moderator rejects unknown event `type` values, and nova
//! installs new riverctl releases automatically, so a stream started without
//! the flag must print exactly what it printed before this module existed.
//! [`RoomEventTracker`] built from an empty kind list does nothing at all: it
//! keeps no baseline and never prints.
//!
//! The first state a stream sees is the baseline and is recorded silently, the
//! same way the message path seeds its seen-set, so a stream start never
//! reports the whole roster as "added".

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;

use anyhow::Result;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::configuration::Configuration;
use river_core::room_state::member::MemberId;
use river_core::room_state::provisional::AdmissionEvidence;
use river_core::ChatRoomStateV1;
use serde_json::{json, Value};

use crate::output::OutputFormat;

/// A group of opt-in stream events, as named on the command line
/// (`--events membership,bans`).
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StreamEventKind {
    /// `member_added` and `member_removed`.
    Membership,
    /// `ban_added` and `ban_removed`.
    Bans,
    /// `nickname_changed`.
    Nicknames,
    /// `config_changed`.
    Config,
}

/// Tracks the previous room state of a stream and turns each new state into
/// the opt-in events the caller asked for.
#[derive(Default)]
pub struct RoomEventTracker {
    kinds: BTreeSet<StreamEventKind>,
    baseline: Option<ChatRoomStateV1>,
}

impl RoomEventTracker {
    pub fn new(kinds: &[StreamEventKind]) -> Self {
        Self {
            kinds: kinds.iter().copied().collect(),
            baseline: None,
        }
    }

    /// Whether any opt-in event was requested. When not, the tracker keeps no
    /// state and prints nothing.
    pub fn is_enabled(&self) -> bool {
        !self.kinds.is_empty()
    }

    /// Record `state` as the baseline without emitting anything.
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
    ) -> Vec<Value> {
        if !self.is_enabled() {
            return Vec::new();
        }
        match self.baseline.replace(state.clone()) {
            None => Vec::new(),
            Some(prev) => room_events(&prev, state, room_owner_key, secrets, &self.kinds),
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
            writeln!(out, "{}", event_line(event, format)?)?;
        }
        out.flush()?;
        Ok(())
    }
}

fn b58(vk: &VerifyingKey) -> String {
    bs58::encode(vk.as_bytes()).into_string()
}

/// Who is in the room in `state`: full members and proof-of-work admitted
/// provisional entries. The owner is never in either list and is handled
/// separately.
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

fn key_json(states: &[&ChatRoomStateV1], room_owner_key: &VerifyingKey, id: MemberId) -> Value {
    key_of(states, room_owner_key, id)
        .map(|vk| Value::String(b58(&vk)))
        .unwrap_or(Value::Null)
}

/// The member's nickname as the stream shows it elsewhere, decrypted with
/// `secrets` where possible. Raw: JSON escaping makes it safe, and the human
/// line escapes it separately.
fn nickname(
    state: &ChatRoomStateV1,
    id: MemberId,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<String> {
    state.member_info.canonical(id).map(|info| {
        crate::api::unseal_nickname_display(&info.member_info.preferred_nickname, secrets)
    })
}

/// Every opt-in event between `prev` and `cur`, restricted to `kinds`, in a
/// fixed order: `config_changed`, `ban_added`, `ban_removed`,
/// `member_removed`, `member_added`, `nickname_changed`. Within one type,
/// events are ordered by member id (bans by ban id).
pub fn room_events(
    prev: &ChatRoomStateV1,
    cur: &ChatRoomStateV1,
    room_owner_key: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
    kinds: &BTreeSet<StreamEventKind>,
) -> Vec<Value> {
    let room = b58(room_owner_key);
    let both = [cur, prev];
    let mut events = Vec::new();

    if kinds.contains(&StreamEventKind::Config) {
        let (p, c) = (
            &prev.configuration.configuration,
            &cur.configuration.configuration,
        );
        let changed = changed_config_fields(p, c);
        if !changed.is_empty() {
            events.push(json!({
                "type": "config_changed",
                "room": room,
                "configuration_version": c.configuration_version,
                "previous_configuration_version": p.configuration_version,
                "changed": changed,
            }));
        }
    }

    if kinds.contains(&StreamEventKind::Bans) {
        let (prev_bans, cur_bans) = (ban_records(prev), ban_records(cur));
        for (id, ban) in &cur_bans {
            if !prev_bans.contains_key(id) {
                events.push(ban.to_json("ban_added", &room, &both, room_owner_key, id));
            }
        }
        for (id, ban) in &prev_bans {
            if !cur_bans.contains_key(id) {
                events.push(ban.to_json("ban_removed", &room, &both, room_owner_key, id));
            }
        }
    }

    let (prev_present, cur_present) = (Presence::of(prev), Presence::of(cur));

    if kinds.contains(&StreamEventKind::Membership) {
        let banned: BTreeSet<MemberId> = ban_records(cur)
            .into_values()
            .map(|b| b.banned_member)
            .collect();
        let prev_ids = prev_present
            .members
            .keys()
            .chain(prev_present.provisional.keys())
            .collect::<BTreeSet<_>>();
        for id in prev_ids {
            if cur_present.contains(id) {
                continue;
            }
            let (vk, provisional) = match prev_present.members.get(id) {
                Some((vk, _)) => (*vk, false),
                None => (prev_present.provisional[id], true),
            };
            events.push(json!({
                "type": "member_removed",
                "room": room,
                "member": id.to_string(),
                "member_verifying_key": b58(&vk),
                "nickname": nickname(prev, *id, secrets),
                "provisional": provisional,
                "reason": if banned.contains(id) { "banned" } else { "pruned" },
            }));
        }

        for (id, vk) in &cur_present.provisional {
            if prev_present.contains(id) {
                continue;
            }
            let how = match cur
                .provisional
                .entries
                .iter()
                .find(|e| e.member_id() == *id)
                .map(|e| &e.provisional.evidence)
            {
                Some(AdmissionEvidence::Pow { .. }) | None => "proof_of_work",
            };
            events.push(json!({
                "type": "member_added",
                "room": room,
                "member": id.to_string(),
                "member_verifying_key": b58(vk),
                "nickname": nickname(cur, *id, secrets),
                "how": how,
                "provisional": true,
                "invited_by": Value::Null,
                "invited_by_verifying_key": Value::Null,
            }));
        }
        for (id, (vk, inviter)) in &cur_present.members {
            let how = if prev_present.members.contains_key(id) {
                continue;
            } else if prev_present.provisional.contains_key(id) {
                "sponsored"
            } else {
                "invited"
            };
            events.push(json!({
                "type": "member_added",
                "room": room,
                "member": id.to_string(),
                "member_verifying_key": b58(vk),
                "nickname": nickname(cur, *id, secrets),
                "how": how,
                "provisional": false,
                "invited_by": inviter.to_string(),
                "invited_by_verifying_key": key_json(&both, room_owner_key, *inviter),
            }));
        }
    }

    if kinds.contains(&StreamEventKind::Nicknames) {
        let owner_id = MemberId::from(room_owner_key);
        let mut ids: BTreeSet<MemberId> = cur_present
            .members
            .keys()
            .chain(cur_present.provisional.keys())
            .filter(|id| prev_present.contains(id))
            .copied()
            .collect();
        ids.insert(owner_id);
        for id in ids {
            let (old, new) = (nickname(prev, id, secrets), nickname(cur, id, secrets));
            // A record that disappears is not a rename; nothing to report.
            if new.is_none() || old == new {
                continue;
            }
            events.push(json!({
                "type": "nickname_changed",
                "room": room,
                "member": id.to_string(),
                "member_verifying_key": key_json(&both, room_owner_key, id),
                "previous_nickname": old,
                "nickname": new,
            }));
        }
    }

    events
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

/// A ban, from either list, reduced to what an event reports.
struct BanRecord {
    banned_member: MemberId,
    banned_by: MemberId,
    banned_at: river_core::SignedTime,
    provisional: bool,
}

impl BanRecord {
    fn to_json(
        &self,
        kind: &str,
        room: &str,
        states: &[&ChatRoomStateV1],
        room_owner_key: &VerifyingKey,
        ban_id: &str,
    ) -> Value {
        json!({
            "type": kind,
            "room": room,
            "ban_id": ban_id,
            "banned_member": self.banned_member.to_string(),
            "banned_member_verifying_key": key_json(states, room_owner_key, self.banned_member),
            "banned_by": self.banned_by.to_string(),
            "banned_by_verifying_key": key_json(states, room_owner_key, self.banned_by),
            "banned_at": crate::signed_time::utc_datetime(self.banned_at).to_rfc3339(),
            "provisional": self.provisional,
        })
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

/// The line a stream prints for `event`: the JSON object itself, or a short
/// human-readable summary.
pub fn event_line(event: &Value, format: &OutputFormat) -> Result<String> {
    if matches!(format, OutputFormat::Json) {
        return Ok(serde_json::to_string(event)?);
    }
    let s = |k: &str| event[k].as_str().unwrap_or("?").to_string();
    let who = |id: &str, nick: &str| match event[nick].as_str() {
        Some(n) => format!("{} ({})", s(id), crate::deputies::display_nickname(n)),
        None => s(id),
    };
    Ok(match event["type"].as_str().unwrap_or("") {
        "member_added" => match s("how").as_str() {
            "proof_of_work" => format!(
                "[member added] {} (provisional, proof of work)",
                who("member", "nickname")
            ),
            how => format!(
                "[member added] {} ({how} by {})",
                who("member", "nickname"),
                s("invited_by")
            ),
        },
        "member_removed" => format!(
            "[member removed] {} ({})",
            who("member", "nickname"),
            s("reason")
        ),
        "ban_added" => format!("[ban added] {} by {}", s("banned_member"), s("banned_by")),
        "ban_removed" => format!(
            "[ban removed] {} (was by {})",
            s("banned_member"),
            s("banned_by")
        ),
        "nickname_changed" => format!(
            "[nickname] {}: {} -> {}",
            s("member"),
            event["previous_nickname"]
                .as_str()
                .map(crate::deputies::display_nickname)
                .unwrap_or_else(|| "(none)".to_string()),
            crate::deputies::display_nickname(&s("nickname")),
        ),
        "config_changed" => format!(
            "[config] version {} -> {}: {}",
            event["previous_configuration_version"],
            event["configuration_version"],
            event["changed"]
                .as_array()
                .map(|a| a
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ),
        other => format!("[{other}]"),
    })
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
        StreamEventKind::Membership,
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
                &kinds.iter().copied().collect(),
            )
        }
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
        let events = room.events(&prev, &[StreamEventKind::Membership]);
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

        let events = room.events(&prev, &[StreamEventKind::Membership]);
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
                StreamEventKind::Membership,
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

        let mut off = RoomEventTracker::new(&[]);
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

        let mut seeded = RoomEventTracker::new(&ALL);
        seeded.seed(&room.state);
        assert!(seeded.observe(&room.state, &vk, &secrets).is_empty());

        let mut unseeded = RoomEventTracker::new(&ALL);
        assert!(unseeded.observe(&room.state, &vk, &secrets).is_empty());

        // After the baseline, a change is reported once.
        room.invite(&sk(5), &owner);
        assert_eq!(
            types(&unseeded.observe(&room.state, &vk, &secrets)),
            ["member_added"]
        );
        assert!(unseeded.observe(&room.state, &vk, &secrets).is_empty());
    }

    #[test]
    fn human_lines_name_the_event() {
        let mut room = Room::new();
        let owner = room.owner.clone();
        let prev = room.state.clone();
        room.invite(&sk(2), &owner);
        room.nick(&sk(2), 1, "Al\u{1b}ice");
        let events = room.events(&prev, &ALL);
        let line = event_line(&events[0], &OutputFormat::Human).unwrap();
        assert!(line.starts_with("[member added] "), "{line}");
        assert!(line.contains("invited by"), "{line}");
        assert!(
            !line.contains('\u{1b}'),
            "a nickname must be escaped on the terminal: {line}"
        );
        let json_line = event_line(&events[0], &OutputFormat::Json).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json_line).unwrap(),
            events[0]
        );
    }
}
