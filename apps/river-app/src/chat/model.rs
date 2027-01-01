//! What the chat screen shows, as plain data.
//!
//! These are view models local to this crate. They are shaped after River's room state
//! (`common/src/room_state/`) but deliberately do not depend on `river-core` yet: the screen is
//! built and tested against example data first, and wiring it to a node is a later step.

/// A member's id within a room. In River this is derived from their verifying key.
pub type MemberId = u32;

/// A message's id within a room.
pub type MessageId = u32;

/// The link scheme that marks a mention chip in a message's markdown. Random per process and
/// never shown, so message text cannot forge a chip by writing a link with it.
pub fn mention_scheme() -> &'static str {
    use std::hash::{BuildHasher, Hasher};
    static SCHEME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SCHEME.get_or_init(|| {
        let n = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        format!("rvm-{n:016x}")
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: MemberId,
    pub nickname: String,
    pub role: Role,
    /// River's member id in decimal, which the web UI shows as "Member ID". Stable across
    /// updates, unlike `id`.
    pub uid: String,
    /// River's full 64-bit member id (the hash a `MemberId` wraps), which `uid` abbreviates to a
    /// label of 40 bits. What a direct message is addressed by: never `uid`, which two members
    /// can be made to share. Equal to `order` for a room read from the node.
    pub full_id: i64,
    /// Who invited them. `None` for the owner, and when the inviter is no longer a member.
    pub invited_by: Option<MemberId>,
    /// Their verifying key, in base58. Empty when this computer does not know it.
    pub key: String,
    /// Whether they chose the nickname shown: false for a stand-in ("Member <id>") used when
    /// they have none this computer can read.
    pub claimed: bool,
    /// Who made them a deputy, as this viewer sees it (the web UI's `DeputyBadge`): only the
    /// owner, you, and the people who invited you count. Empty for anyone who is not a deputy
    /// to you, and for the owner.
    pub deputized_by: Vec<Appointer>,
    /// Whether this deputy can get you removed from the room. `None` unless they are a deputy,
    /// and for yourself.
    pub can_ban_you: Option<bool>,
    /// Whether they are one of YOUR deputies (listed in your own record, counting a change of
    /// yours still on its way), which the web UI's deputy button decides Revoke by.
    pub my_deputy: bool,
    /// River's own ordering of member ids (the hash a `MemberId` wraps), which the web UI sorts
    /// protected names by. `uid` is a label and does not sort the same way. 0 in example rooms.
    pub order: i64,
    /// Whether `nickname` is a name a CURRENT member of the room chose: false for a stand-in
    /// ("Member <id>") and for someone kept only to name an old message or reaction. Unlike
    /// `claimed`, true for a newcomer who wrote. What the duplicate-name tag compares
    /// (freenet/river#1213, `name_tags.rs`).
    pub named: bool,
    /// The start of their member ID, shown after their name because another current member's
    /// name looks the same (`Ravon · 6TYP`). Set by `name_tags::tag_members`.
    pub tag: Option<String>,
}

/// One appointer behind a deputy's shield. The owner and you are kept apart from other members
/// because the web UI words them as trusted labels and never by nickname.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appointer {
    Owner,
    You,
    Member(MemberId),
}

impl Member {
    /// The web UI's `DeputyBadge::tooltip`: who appointed them and what that means for you,
    /// built from fixed wording and a count, never from a nickname (a name could forge a role
    /// label in a flat sentence). `None` for someone who is not a deputy to you.
    pub fn deputy_tooltip(&self) -> Option<String> {
        if self.deputized_by.is_empty() {
            return None;
        }
        let has = |a: Appointer| self.deputized_by.contains(&a);
        let others = self
            .deputized_by
            .iter()
            .filter(|a| matches!(a, Appointer::Member(_)))
            .count();
        let mut parts: Vec<String> = Vec::new();
        if has(Appointer::Owner) {
            parts.push("the room owner".into());
        }
        if has(Appointer::You) {
            parts.push("you".into());
        }
        match others {
            0 => {}
            1 => parts.push("another member".into()),
            n => parts.push(format!("{n} other members")),
        }
        let who = match parts.len() {
            1 => parts.remove(0),
            2 => format!("{} and {}", parts[0], parts[1]),
            _ => format!("{}, {} and {}", parts[0], parts[1], parts[2]),
        };
        Some(match self.can_ban_you {
            Some(true) => format!("Deputy (appointed by {who}). Can ban you."),
            Some(false) => format!("Deputy (appointed by {who}). Cannot ban you."),
            None => format!("Deputy (appointed by {who})"),
        })
    }
}

impl Member {
    /// A member known only by name and role, as in the example rooms: its `uid` is its `id`.
    pub fn new(id: MemberId, nickname: impl Into<String>, role: Role) -> Self {
        Member {
            id,
            nickname: nickname.into(),
            role,
            uid: id.to_string(),
            full_id: i64::from(id),
            invited_by: None,
            key: String::new(),
            claimed: true,
            deputized_by: Vec::new(),
            can_ban_you: None,
            my_deputy: false,
            order: 0,
            named: true,
            tag: None,
        }
    }

    /// The name as shown wherever a member is named: with their tag when another member's name
    /// looks the same (freenet/river#1213). Never written into a message: a mention or a reply
    /// carries `nickname`.
    pub fn shown_name(&self) -> String {
        super::name_tags::tagged(&self.nickname, self.tag.as_deref())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Owner,
    Member,
    /// Holds a deputy grant that counts in this viewer's view (see `Member::deputized_by`).
    Deputy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reaction {
    pub emoji: String,
    /// Who reacted, in the order they did.
    pub by: Vec<MemberId>,
}

/// What a reply to a message carries besides its text: the target's id, its author's name and a
/// preview of what it said. Built in one place (`LiveRoom::reply_wrap`) for both sending and
/// the composer's size counter, so the counter measures what is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyWrap {
    pub id: river_core::room_state::message::MessageId,
    pub author_name: String,
    pub preview: String,
}

/// How many characters of the replied-to message a reply quotes.
pub const REPLY_WRAP_CHARS: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyTo {
    pub message: MessageId,
    pub author: MemberId,
    /// A preview of the message replied to, as River stores it beside the reply.
    pub preview: String,
}

/// A message of yours that the node has not taken yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    /// Its entry in the outbox, for Retry and Discard.
    pub entry: u64,
    /// Why it was not sent; `None` while it is still being sent.
    pub failed: Option<String>,
    /// Whether Retry can send it again.
    pub retry: bool,
}

/// A change of yours to whether one member is your deputy, not yet taken by the node or failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeputyChange {
    /// The member, by `Member::uid`.
    pub uid: String,
    /// Whether it makes them a deputy (`true`) or ends that.
    pub grant: bool,
    pub pending: Pending,
}

/// A newcomer (admitted by proof of work, not invited) and what their "NEW" marker does for
/// this viewer (freenet/river#1222, [`crate::rooms::sponsor`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Newcomer {
    /// `Member::uid`.
    pub uid: String,
    /// `Member::full_id`: what a sponsorship is addressed by.
    pub full_id: i64,
    pub name: String,
    pub mark: NewcomerMark,
    /// Their newest visible message in `Room::messages`, for Jump to message in the waiting list.
    pub latest_message: Option<MessageId>,
}

/// For a provisional newcomer: their per-author message allowance and held records, so
/// reaction and delete controls can warn before evicting a visible message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewcomerEviction {
    pub allowance: usize,
    pub records: Vec<bool>,
    pub key_indices: std::collections::HashMap<String, usize>,
}

/// What a newcomer's marker does for the viewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewcomerMark {
    /// A plain marker: the viewer cannot sponsor (a newcomer themselves, or no key here).
    Inert,
    /// A plain marker, because the room is too full to sponsor anyone: held of max members.
    NearlyFull { held: usize, max: usize },
    /// The marker is the Sponsor control.
    Sponsor,
    /// The viewer's sponsorship of them is on its way, or failed.
    Sponsoring(Pending),
}

/// What a ban would do to the room's other bans (the room keeps a fixed number of them).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BanPreview {
    /// Members whose existing ban the room would lift to keep this one, by name.
    pub lifts: Vec<String>,
    /// The room would not keep this ban itself: it is full of bans that outrank it.
    pub refused: bool,
}

/// Whether the viewer is offered Ban for one member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BanOffer {
    Allowed,
    /// The viewer holds the authority but may not use it here, and why.
    Withheld(String),
}

/// Something you did that could not be sent and has no message row to say so on (an edit, a
/// deletion, a reaction).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub entry: u64,
    pub text: String,
    /// Whether Retry can send it again (not when what it acted on is gone).
    pub retry: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub id: MessageId,
    /// Stable across updates, unlike `id`: what an action on this message names.
    pub key: String,
    pub author: MemberId,
    /// Minutes since the start of day 0 of message time. The chat knows which calendar date
    /// day 0 is (`Chat::day_zero`), which the day headings use.
    pub time: u32,
    /// How long after it was sent the message reached this app, in seconds. `None` when that is
    /// not known (history read at the start, your own message) or the clocks disagree.
    pub delay_secs: Option<u64>,
    pub text: String,
    /// The text as written, which an edit starts from: mention tokens (`@[name](rv:id)`) as
    /// they are stored, where `text` shows names. Empty when this computer can't read the
    /// message, which then can't be edited.
    pub source: String,
    /// `source` as markdown for display: each mention token a link to `mention_scheme()`
    /// (`[@name](<scheme>:self:<uid>|member:<uid>|unknown)`, the uid being the `Member::uid` of a
    /// member this room knows). Empty when this computer can't read the
    /// message, whose `text` is then shown as plain text.
    pub md: String,
    pub reply_to: Option<ReplyTo>,
    /// A reply whose target is not in the room (pruned, deleted, moderated): drawn as "Original
    /// message unavailable", as the web UI does. `reply_to` is then `None`.
    pub reply_gone: bool,
    pub reactions: Vec<Reaction>,
    pub edited: bool,
    /// `Some` for a message of yours still on its way, or one that failed.
    pub pending: Option<Pending>,
}

/// Who joined the room, as one quiet line in the conversation. Consecutive join events (none of
/// the room's messages between them) within an hour of the one before fold into one entry, as in
/// the web UI. Not a message: it has no author group, no actions, no reactions, and it is never
/// unread, searched or notified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Join {
    /// Stable across updates: the key of the first event folded in.
    pub key: String,
    /// Who joined, in join order.
    pub names: Vec<String>,
    /// The newest event's time, in the units of `Message::time`.
    pub time: u32,
    /// How many of the room's messages come before this line.
    pub before: usize,
}

/// A list of one byte range (a `vec![r]` of a range is what clippy takes for a mistake).
fn one_range(r: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
    std::iter::once(r).collect()
}

impl Join {
    /// The line the web UI shows ("Ann joined", "Ann and Bo joined", "3 people joined") and the
    /// byte ranges in it to set in bold (the names). Three or more are not named in the line.
    pub fn line(&self) -> (String, Vec<std::ops::Range<usize>>) {
        match self.names.as_slice() {
            [a] => (format!("{a} joined"), one_range(0..a.len())),
            [a, b] => (
                format!("{a} and {b} joined"),
                vec![0..a.len(), a.len() + 5..a.len() + 5 + b.len()],
            ),
            names => (format!("{} people joined", names.len()), Vec::new()),
        }
    }
}

/// The room's limits, as its configuration sets them (the web UI's room details fields).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub max_members: usize,
    pub max_recent_messages: usize,
    /// Bytes.
    pub max_message_size: usize,
    pub max_user_bans: usize,
    /// Bytes.
    pub max_nickname_size: usize,
    /// Bytes.
    pub max_room_name: usize,
    /// Bytes.
    pub max_room_description: usize,
}

/// How much of its limits a room uses now, which lowering a limit below cuts off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Members, not counting the owner.
    pub members: usize,
    /// Bans the room holds.
    pub bans: usize,
    /// Messages (and their actions) the room holds.
    pub messages: usize,
}

/// What the room details dialog shows beyond the name, description and privacy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    /// The room's contract id, which the web UI shows as "Contract ID".
    pub contract_id: String,
    /// The owner's verifying key in base58: the web UI's "Room Public Key".
    pub owner_key: String,
    pub limits: Limits,
    pub usage: Usage,
    /// The version of the secret the room is sealed under now (0 for a public room).
    pub secret_version: u32,
    /// The room name as stored, which an edit starts from; empty when this computer can't
    /// read it (a private room's secret has not arrived).
    pub name_source: String,
    /// The description as stored, likewise.
    pub description_source: String,
    /// Whether the viewer can change the room here, and for the owner who can't, why not.
    pub editable: Editable,
    /// An edit of the room's details that is on its way or failed.
    pub pending: Option<Pending>,
    /// Whether the viewer can rotate the room's secret (the web UI's Rotate button).
    pub rotate: RotateOffer,
    /// A rotation of the secret that is on its way or failed.
    pub rotation: Option<Pending>,
    /// The room has an open-admission policy. In a public room anyone can join ("Anyone can
    /// join"); in a private one it is unused (`open_unused`).
    pub open: bool,
    /// The room is private and has an open-admission policy anyway: it lets nobody in (River
    /// ignores it in a private room), and the owner can remove it.
    pub open_unused: bool,
    /// The room's open-admission policy has no proof of work, so nobody can join by solving one.
    pub open_no_pow: bool,
    /// The room is public, open to anyone, and opted into Atlas Discover (`listed = true`).
    pub listed: bool,
}

/// Whether the viewer is offered the secret's Rotate button.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RotateOffer {
    /// Not the owner of a private room: no button.
    #[default]
    No,
    Allowed,
    /// The owner, who can't from here, and why (shown dimmed).
    Blocked(String),
}

/// Whether the viewer can edit the room's details.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Editable {
    /// Not the owner: the dialog only shows.
    #[default]
    No,
    /// The owner, who can.
    Yes,
    /// The owner, who can't from here, and why.
    Blocked(String),
}

/// What the composer says to a newcomer an open room pruned (the web UI's `readmit_note`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejoin {
    /// What their next message does, or why the room will not take them back now.
    pub note: String,
    /// Where the proof of work that rejoins them stands, while anything waits for it. Cancel
    /// stops it.
    pub proof: Option<Proof>,
    /// What waits for the proof, oldest first: a message's text, else what it is ("Your
    /// reaction").
    pub waiting: Vec<String>,
    /// The room was joined from its link and holds nothing of the user's yet: the proof joins
    /// them for the first time, so it is said as joining, not rejoining.
    pub first: bool,
}

/// Where a rejoin's proof of work stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// Not started yet: it starts on the next send attempt.
    Starting,
    /// Being solved: how far along, in percent of the expected work (held below 100).
    Working(u8),
    /// Stopped until River is connected to the node again, this far along.
    Paused(u8),
    /// Waiting for another room's proof to finish first (one runs at a time).
    BehindAnotherRoom,
    /// Not started, and River is not connected to the node: it starts once it is.
    WaitingForConnection,
}

/// A room's read position, as the node keeps it for every device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadTo {
    /// The key of the last message read, which the room may no longer show.
    pub key: String,
    /// How many of `Room::messages`, from the first, are up to it.
    pub shown: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Room {
    /// Stable across renames; River uses the owner's verifying key.
    pub key: String,
    pub name: String,
    pub description: String,
    pub private: bool,
    pub members: Vec<Member>,
    pub messages: Vec<Message>,
    /// Join lines, shown between the messages at `Join::before`.
    pub joins: Vec<Join>,
    /// The room holds as many messages as it keeps, so it has dropped older ones.
    pub full: bool,
    /// Which member this device is in the room.
    pub me: MemberId,
    /// This device's [`Member::full_id`] in the room, known even when `members` has no entry for
    /// `me` (removed, or inactive and pruned). 0 without a local identity.
    pub me_full_id: i64,
    /// Messages that arrived since this device last read the room.
    pub unread: usize,
    /// How far the node has the room as read. `None` when it was never read: `unread` is then 0
    /// without meaning "all read".
    pub read_to: Option<ReadTo>,
    /// Messages (by key) dated ahead of this device's clock when the room was read from the node
    /// ([`crate::signed_time::is_ahead`]). They come last in `messages` whatever arrives, so the
    /// read position is never put on one: it would cover what arrives until its time comes.
    pub ahead: std::collections::BTreeSet<String>,
    /// Those of them seen on this device: they are read one by one, and are never in `unread`.
    /// Kept for this session only.
    pub seen_ahead: std::collections::BTreeSet<String>,
    /// The messages (by key) their authors deleted, as far as the room still knows.
    pub deleted: std::collections::BTreeSet<String>,
    /// Why you can't send here, if you can't: the composer says it instead of taking text.
    pub send_block: Option<String>,
    /// For a newcomer an open room pruned: what their next message does, and the proof of work
    /// that rejoins them while it is solved (`crate::rooms::readmit`).
    pub rejoin: Option<Rejoin>,
    /// Whether the room no longer has you as a member: banned from it, or not in its member
    /// list. False for every other reason you can't send (no key here, no secret yet, a hold
    /// for an update): those are still your room. Decided from the same check as `send_block`.
    pub not_member: bool,
    /// Edits, deletions and reactions of yours that could not be sent.
    pub notices: Vec<Notice>,
    /// The longest nickname, in bytes, the room takes (its `max_nickname_size`, held to the
    /// contract's ceiling). Example rooms use the room's default.
    pub nickname_limit: usize,
    /// A change of your own nickname that the node has not taken yet, or that failed.
    pub own_nickname: Option<Pending>,
    /// Why your nickname can't be changed now even though you can write, if it can't: the room
    /// removed you for inactivity, and only a message brings you back.
    pub nickname_block: Option<String>,
    /// Changes of yours to who your deputies are that the node has not taken yet, or that
    /// failed, by member.
    pub deputy_changes: Vec<DeputyChange>,
    /// Why your deputies can't be changed now, if they can't: you can't write here, the room
    /// removed you for inactivity, or you have no nickname to carry over.
    pub deputy_block: Option<String>,
    /// Why nobody more can be made a deputy now, though one can be revoked: no nickname or
    /// record to build the change on.
    pub deputy_grant_block: Option<String>,
    /// Which members the viewer is offered Ban for, by `Member::uid`, or told why not (the web
    /// UI's `ban_gate`). A member with no entry is one the viewer has no ban authority over.
    pub ban_offers: std::collections::HashMap<String, BanOffer>,
    /// What banning one member would do to the room's other bans, for the member the viewer
    /// asked about (by `Member::uid`); empty until asked ([`crate::rooms::Action::PreviewBan`]).
    pub ban_preview: std::collections::HashMap<String, BanPreview>,
    /// Whether you already have the most deputies a member can have, so nobody more can be added.
    pub deputies_full: bool,
    /// For a newcomer (admitted by proof of work, not yet sponsored): what the room keeps of
    /// their messages and until when, in the web UI's words (`newcomer_limit.rs`), shown above
    /// the composer. `None` for everyone else.
    pub newcomer_note: Option<String>,
    /// For a newcomer whose next message would make the room drop their oldest one: the line
    /// that says so, above the composer (the web UI's `newcomer_limit::send_warning`).
    pub newcomer_send_warning: Option<String>,
    /// For a newcomer: allowance and held records used by reaction and delete eviction warnings.
    pub newcomer_eviction: Option<NewcomerEviction>,
    /// Whether the room would refuse the viewer's invitations because they are a newcomer (held
    /// or pushed out), so Invite someone is dimmed and says when it works.
    pub newcomer_cannot_invite: bool,
    pub details: Details,
    /// For rooms read from the node: each message's reply wrapper, by key, exactly as sending
    /// builds it. A key missing from it is a message the node no longer shows, which a reply
    /// fails on. `None` for example rooms, which send nothing.
    pub wraps: Option<std::collections::HashMap<String, ReplyWrap>>,
    /// The names current members chose who are not in `members`: newcomers who have not
    /// written. They count as current members for the name tags, so the nickname notice counts
    /// them too (freenet/river#1213). Each is the member's full id and the name.
    pub silent_names: Vec<(i64, String)>,
    /// The room's newcomers, written or silent, with what each one's marker does for this
    /// viewer, and those whose sponsorship by the viewer is on its way.
    pub newcomers: Vec<Newcomer>,
}

impl Room {
    pub fn member(&self, id: MemberId) -> Option<&Member> {
        self.members.iter().find(|m| m.id == id)
    }

    /// The member a direct-message thread names (`DmThread::peer_key`): by their full id, which
    /// no two members share.
    pub fn member_by_peer_key(&self, key: &str) -> Option<&Member> {
        let full_id: i64 = key.parse().ok()?;
        self.members
            .iter()
            .find(|m| m.full_id == full_id && m.full_id.to_string() == key)
    }

    /// Whether another member has the same `uid` label as `m`.
    pub fn label_shared(&self, m: &Member) -> bool {
        self.members.iter().filter(|x| x.uid == m.uid).count() > 1
    }

    /// The member with this full River id, which no two members share.
    pub fn member_by_full_id(&self, full_id: i64) -> Option<&Member> {
        self.members.iter().find(|m| m.full_id == full_id)
    }

    pub fn member_by_uid(&self, uid: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.uid == uid)
    }

    pub fn nickname(&self, id: MemberId) -> &str {
        self.member(id).map_or("Unknown", |m| m.nickname.as_str())
    }

    /// [`Member::shown_name`] of `id`: the name to show, never to send.
    pub fn shown_name(&self, id: MemberId) -> String {
        self.member(id)
            .map_or_else(|| "Unknown".to_owned(), Member::shown_name)
    }

    /// Every current member's chosen name, by full id: the members who chose one
    /// ([`Member::named`]) and the silent newcomers. The set the tags are worked out from.
    pub fn names_in_use(&self) -> impl Iterator<Item = (i64, Option<&str>)> {
        self.members
            .iter()
            .map(|m| (m.full_id, m.named.then_some(m.nickname.as_str())))
            .chain(
                self.silent_names
                    .iter()
                    .map(|(id, name)| (*id, Some(name.as_str()))),
            )
    }

    /// The newcomer with this full id, if they are one (or are being sponsored).
    pub fn newcomer(&self, full_id: i64) -> Option<&Newcomer> {
        self.newcomers.iter().find(|n| n.full_id == full_id)
    }

    pub fn last_message(&self) -> Option<&Message> {
        self.messages.last()
    }

    fn next_message_id(&self) -> MessageId {
        self.messages
            .iter()
            .map(|m| m.id.saturating_add(1))
            .max()
            .unwrap_or(1)
    }

    /// Append a message from this device. `time` never runs backwards, so the history stays
    /// in order even if the clock does.
    pub fn send(&mut self, text: &str, time: u32) -> MessageId {
        let id = self.next_message_id();
        let time = self.last_message().map_or(time, |m| time.max(m.time));
        self.messages.push(Message {
            id,
            key: id.to_string(),
            author: self.me,
            time,
            text: text.to_owned(),
            source: text.to_owned(),
            md: text.to_owned(),
            reply_to: None,
            reply_gone: false,
            reactions: Vec::new(),
            edited: false,
            pending: None,
            delay_secs: None,
        });
        id
    }

    pub fn message_by_key(&self, key: &str) -> Option<&Message> {
        self.messages.iter().find(|m| m.key == key)
    }

    /// A reply from this device to the message keyed `target`, in memory (example rooms).
    pub fn reply(&mut self, text: &str, time: u32, target: &str) -> Option<MessageId> {
        let t = self.message_by_key(target)?;
        let reply = ReplyTo {
            message: t.id,
            author: t.author,
            preview: preview(&t.text, 100),
        };
        let id = self.send(text, time);
        if let Some(m) = self.messages.iter_mut().find(|m| m.id == id) {
            m.reply_to = Some(reply);
        }
        Some(id)
    }

    /// Change the text of your message keyed `target`, in memory (example rooms).
    pub fn edit(&mut self, target: &str, text: &str) -> bool {
        let me = self.me;
        match self
            .messages
            .iter_mut()
            .find(|m| m.key == target && m.author == me)
        {
            Some(m) => {
                m.text = text.to_owned();
                m.source = text.to_owned();
                m.edited = true;
                true
            }
            None => false,
        }
    }

    /// Remove your message keyed `target`, in memory (example rooms).
    pub fn delete(&mut self, target: &str) -> bool {
        let me = self.me;
        let before = self.messages.len();
        self.messages
            .retain(|m| !(m.key == target && m.author == me));
        self.messages.len() != before
    }

    /// Eviction warning for toggling a reaction, if the viewer is a provisional newcomer at cap.
    pub fn reaction_eviction_warning(
        &self,
        has_existing: bool,
        same_emoji: bool,
    ) -> Option<&'static str> {
        let ev = self.newcomer_eviction.as_ref()?;
        crate::rooms::outbox::reaction_warning(ev.allowance, &ev.records, has_existing, same_emoji)
    }

    /// Eviction warning for the reaction picker banner on a message.
    pub fn reaction_picker_eviction_warning(&self, has_existing: bool) -> Option<&'static str> {
        let ev = self.newcomer_eviction.as_ref()?;
        crate::rooms::outbox::reaction_picker_warning(ev.allowance, &ev.records, has_existing)
    }

    /// Eviction warning when deleting `message_key` would push out another visible message.
    pub fn delete_eviction_warning(&self, message_key: &str) -> Option<&'static str> {
        let ev = self.newcomer_eviction.as_ref()?;
        let idx = ev.key_indices.get(message_key).copied();
        crate::rooms::outbox::delete_would_drop(ev.allowance, &ev.records, idx)
            .then_some(crate::rooms::outbox::DELETE_WARNING)
    }

    /// Eviction warning when editing `message_key` would push out itself or another message.
    pub fn edit_eviction_warning(&self, message_key: &str) -> Option<&'static str> {
        let ev = self.newcomer_eviction.as_ref()?;
        let idx = ev.key_indices.get(message_key).copied();
        crate::rooms::outbox::edit_warning(ev.allowance, &ev.records, idx)
    }

    /// Your reaction on the message keyed `target`, if any.
    pub fn own_reaction(&self, target: &str) -> Option<&str> {
        self.message_by_key(target)?
            .reactions
            .iter()
            .find(|r| r.by.contains(&self.me))
            .map(|r| r.emoji.as_str())
    }

    /// Toggle your reaction on the message keyed `target`, in memory (example rooms), as River
    /// does: one reaction per member per message, so a different emoji replaces yours.
    pub fn react(&mut self, target: &str, emoji: &str) -> bool {
        let me = self.me;
        let Some(m) = self.messages.iter_mut().find(|m| m.key == target) else {
            return false;
        };
        let same = m
            .reactions
            .iter()
            .any(|r| r.emoji == emoji && r.by.contains(&me));
        for r in &mut m.reactions {
            r.by.retain(|b| *b != me);
        }
        if !same {
            match m.reactions.iter_mut().find(|r| r.emoji == emoji) {
                Some(r) => r.by.push(me),
                None => m.reactions.push(Reaction {
                    emoji: emoji.to_owned(),
                    by: vec![me],
                }),
            }
        }
        m.reactions.retain(|r| !r.by.is_empty());
        true
    }

    /// Whether `m` mentions you or replies to one of your messages: what the web UI's
    /// "Mentions & replies only" mode lets through (`text_mentions_or_replies_to_self`).
    ///
    /// The reply target is the one the message names, read from this room's messages, so a
    /// reply to a message that is no longer in the room is not counted, as in the web UI. A
    /// message you can't read has no mention to find.
    pub fn is_for_me(&self, m: &Message) -> bool {
        self.mentions_me(m) || m.reply_to.as_ref().is_some_and(|r| r.author == self.me)
    }

    /// Whether `m` mentions you by name.
    pub fn mentions_me(&self, m: &Message) -> bool {
        static SELF_TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let tag = SELF_TAG.get_or_init(|| format!("{}:self", mention_scheme()));
        m.md.contains(tag.as_str())
    }

    /// How many of the newest `unread` messages from others mention you or reply to yours:
    /// the unread count of a room in "Mentions & replies only" mode.
    pub fn unread_for_me(&self, unread: usize) -> usize {
        self.newest_unread(unread)
            .filter(|m| self.is_for_me(m))
            .count()
    }

    /// The newest `unread` messages from others, newest first. The node says how many messages
    /// are unread, not which, so they are taken to be these; one in `seen_ahead` is read.
    pub fn newest_unread(&self, unread: usize) -> impl Iterator<Item = &Message> {
        self.messages
            .iter()
            .rev()
            .filter(|m| {
                m.author != self.me && m.pending.is_none() && !self.seen_ahead.contains(&m.key)
            })
            .take(unread)
    }

    /// How many messages in the room someone else wrote: the most `unread` can honestly be.
    pub fn from_others(&self) -> usize {
        self.messages.iter().filter(|m| m.author != self.me).count()
    }
}

/// Consecutive messages by one author, shown under one avatar and name, as the web UI groups
/// them: a new group starts on a new author, a new day, or a gap of more than five minutes.
pub struct Group<'a> {
    pub author: MemberId,
    pub messages: &'a [Message],
}

pub const GROUP_GAP_MINUTES: u32 = 5;
pub const MINUTES_PER_DAY: u32 = 24 * 60;

pub fn groups(messages: &[Message]) -> Vec<Group<'_>> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..=messages.len() {
        let split = i == messages.len() || {
            let (a, b) = (&messages[i - 1], &messages[i]);
            a.author != b.author
                || a.time / MINUTES_PER_DAY != b.time / MINUTES_PER_DAY
                || b.time.saturating_sub(a.time) > GROUP_GAP_MINUTES
        };
        if split {
            out.push(Group {
                author: messages[start].author,
                messages: &messages[start..i],
            });
            start = i;
        }
    }
    out
}

/// "14:05" for a message time.
pub fn clock(time: u32) -> String {
    let m = time % MINUTES_PER_DAY;
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// A message time in full, for its tooltip: "Thu, Nov 19, 2026 14:05", the web UI's
/// `format_utc_as_full_datetime` without seconds (message time has minute resolution).
/// `day_zero` is the date of day 0 in days since 1970-01-01.
pub fn full_time(day_zero: i64, time: u32) -> String {
    let day = day_zero + i64::from(time / MINUTES_PER_DAY);
    let (y, m, d) = civil_from_days(day);
    format!(
        "{}, {} {d:02}, {y} {}",
        &WEEKDAYS[day.rem_euclid(7) as usize][..3],
        &MONTHS[m as usize - 1][..3],
        clock(time)
    )
}

/// The tooltip of a message's time, in the web UI's words (`time_labels`): the time in full, then
/// how long the message took to arrive when that is known.
pub fn time_help(day_zero: i64, m: &Message) -> String {
    let full = full_time(day_zero, m.time);
    match m.delay_secs {
        Some(secs) => format!("{full} (received after {} delay)", format_delay(secs)),
        None => full,
    }
}

/// "12s", "3m", "1h 5m", "2d": the web UI's `format_delay`.
fn format_delay(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => match secs % 3600 / 60 {
            0 => format!("{}h", secs / 3600),
            m => format!("{}h {m}m", secs / 3600),
        },
        _ => format!("{}d", secs / 86400),
    }
}

/// Days since 1970-01-01 for a calendar date (Howard Hinnant's `days_from_civil`).
pub const fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The calendar date `(year, month, day)` of a count of days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

const WEEKDAYS: [&str; 7] = [
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The heading over a day's messages, as the web UI writes it (`format_date_separator_label`
/// in `ui/src/util.rs`): "Today", "Yesterday", "Monday, June 3", and the year too when it is
/// not this year's. Both days count from 1970-01-01.
pub fn day_label(day: i64, today: i64) -> String {
    match today - day {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ => {
            let (y, m, d) = civil_from_days(day);
            let weekday = WEEKDAYS[day.rem_euclid(7) as usize];
            let month = MONTHS[m as usize - 1];
            if y == civil_from_days(today).0 {
                format!("{weekday}, {month} {d}")
            } else {
                format!("{weekday}, {month} {d}, {y}")
            }
        }
    }
}

/// A one-line preview of a message for the room list: whitespace runs (newlines included)
/// become one space, and past `max_chars` it is cut at a word boundary, with trailing
/// punctuation dropped before the "…" so a cut never reads as "up.…".
pub fn preview(text: &str, max_chars: usize) -> String {
    let stripped = super::markdown::strip(text);
    let flat = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let cut: String = flat.chars().take(max_chars).collect();
    // A cut that lands just before a space already ends on a whole word.
    let at_word_end = flat.chars().nth(max_chars).is_some_and(char::is_whitespace);
    let cut = match cut.rfind(' ') {
        _ if at_word_end => cut.as_str(),
        Some(i) if i > 0 => &cut[..i],
        _ => cut.as_str(),
    };
    let cut = cut.trim_end_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
    format!("{cut}…")
}

/// The byte ranges of web links (`https://` or `http://` up to the next space) in `text`, with
/// trailing punctuation left out so "see https://freenet.org." links only the address. A
/// closing ")" stays when the address itself opened one, as Wikipedia links do.
pub fn links(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some((i, scheme)) = ["https://", "http://"]
        .iter()
        .filter_map(|p| text[from..].find(p).map(|i| (i, p.len())))
        .min()
    {
        let start = from + i;
        let mut end = text[start..]
            .find(char::is_whitespace)
            .map_or(text.len(), |n| start + n);
        loop {
            let s = &text[start..end];
            let trim = s.ends_with(['.', ',', '!', '?', ':', ';', '\'', '"'])
                || (s.ends_with(')') && s.matches(')').count() > s.matches('(').count());
            if !trim || end <= start {
                break;
            }
            end -= 1;
        }
        if end > start + scheme {
            out.push(start..end);
        }
        from = end.max(start + 1);
    }
    out
}

/// Up to two initials from a nickname, uppercased: "Ada Lovelace" is "AL", "nova" is "N",
/// and "ßa" is "SS" (uppercasing can give more than one character, so cut after it).
pub fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .take(2)
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: u32, author: u32, time: u32) -> Message {
        Message {
            id,
            key: id.to_string(),
            author,
            time,
            text: String::new(),
            source: String::new(),
            md: String::new(),
            reply_to: None,
            reply_gone: false,
            reactions: vec![],
            edited: false,
            pending: None,
            delay_secs: None,
        }
    }

    fn sizes(m: &[Message]) -> Vec<usize> {
        groups(m).iter().map(|g| g.messages.len()).collect()
    }

    #[test]
    fn groups_split_on_author_gap_and_day() {
        let day = MINUTES_PER_DAY;
        let m = [
            msg(1, 1, 600),
            msg(2, 1, 602),
            msg(3, 2, 603),
            msg(4, 2, 620),
            msg(5, 2, day + 1),
        ];
        assert_eq!(sizes(&m), [2, 1, 1, 1]);
        assert!(groups(&[]).is_empty());
    }

    #[test]
    fn groups_join_at_five_minutes_and_split_past_it() {
        assert_eq!(sizes(&[msg(1, 1, 600), msg(2, 1, 605)]), [2]);
        assert_eq!(sizes(&[msg(1, 1, 600), msg(2, 1, 606)]), [1, 1]);
    }

    #[test]
    fn groups_split_at_midnight_even_two_minutes_apart() {
        assert_eq!(sizes(&[msg(1, 1, 1439), msg(2, 1, 1441)]), [1, 1]);
    }

    #[test]
    fn initials_are_at_most_two_uppercased_characters() {
        assert_eq!(initials("Ada Lovelace"), "AL");
        assert_eq!(initials("nova"), "N");
        assert_eq!(initials("  "), "");
        assert_eq!(initials("ada b c"), "AB");
        assert_eq!(initials("ßa"), "SS");
        assert_eq!(initials("ßa bob"), "SS");
    }

    #[test]
    fn times_and_day_labels() {
        assert_eq!(clock(14 * 60 + 5), "14:05");
        assert_eq!(clock(MINUTES_PER_DAY + 61), "01:01");
        let today = days_from_civil(2026, 11, 6);
        assert_eq!(civil_from_days(today), (2026, 11, 6));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(day_label(today - 1, today), "Yesterday");
        assert_eq!(day_label(today - 2, today), "Wednesday, November 4");
        let last_year = days_from_civil(2025, 6, 3);
        assert_eq!(day_label(last_year, today), "Tuesday, June 3, 2025");
    }

    #[test]
    fn previews_are_one_line_and_cut_cleanly() {
        assert_eq!(preview("one\n\ntwo   three", 40), "one two three");
        assert_eq!(
            preview("Photos are up. Grandma looks happy", 16),
            "Photos are up…"
        );
        assert_eq!(preview("short", 5), "short");
        assert_eq!(preview("abcdefghij", 4), "abcd…");
        // The cut falls just before a space, so the last word is whole and stays.
        assert_eq!(preview("one two three", 7), "one two…");
        assert_eq!(preview("one two three", 6), "one…");
    }

    #[test]
    fn links_stop_at_spaces_and_trailing_punctuation() {
        let t = "see https://freenet.org/quickstart. or (http://a.example/x), done";
        let found: Vec<&str> = links(t).into_iter().map(|r| &t[r]).collect();
        assert_eq!(
            found,
            ["https://freenet.org/quickstart", "http://a.example/x"]
        );
        assert!(links("no links, just https:// alone").is_empty());
        // http:// is one character shorter than https://, so its shortest link is too.
        let t = "at http://a now";
        assert_eq!(
            links(t).into_iter().map(|r| &t[r]).collect::<Vec<_>>(),
            ["http://a"]
        );
        let t = "see https://en.wikipedia.org/wiki/Rust_(language).";
        assert_eq!(
            links(t).into_iter().map(|r| &t[r]).collect::<Vec<_>>(),
            ["https://en.wikipedia.org/wiki/Rust_(language)"]
        );
    }

    #[test]
    fn sending_never_goes_back_in_time() {
        let mut room = Room {
            key: "r".into(),
            name: "r".into(),
            description: String::new(),
            private: false,
            members: vec![],
            messages: vec![msg(7, 2, 900)],
            joins: Vec::new(),
            full: false,
            me: 1,
            me_full_id: 1,
            unread: 0,
            read_to: None,
            ahead: Default::default(),
            seen_ahead: Default::default(),
            deleted: Default::default(),
            send_block: None,
            rejoin: None,
            not_member: false,
            notices: Vec::new(),
            nickname_limit: 50,
            own_nickname: None,
            nickname_block: None,
            deputy_changes: Vec::new(),
            deputy_block: None,
            deputy_grant_block: None,
            ban_offers: Default::default(),
            ban_preview: Default::default(),
            deputies_full: false,
            newcomer_note: None,
            newcomer_send_warning: None,
            newcomer_eviction: None,
            newcomer_cannot_invite: false,
            wraps: None,
            silent_names: Vec::new(),
            newcomers: Vec::new(),
            details: Details::default(),
        };
        let id = room.send("hi", 100);
        assert_eq!(id, 8);
        let last = room.last_message().unwrap();
        assert_eq!((last.author, last.time, last.text.as_str()), (1, 900, "hi"));
        room.messages[0].id = u32::MAX;
        assert_eq!(room.send("again", 900), u32::MAX);
    }
}
