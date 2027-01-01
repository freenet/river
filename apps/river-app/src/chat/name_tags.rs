//! A short member-ID tag next to names that two or more current members share
//! (freenet/river#1213): `Ravon · 6TYP`. The rules are the web UI's
//! (`ui/src/util/name_collision.rs`, whose header explains them): the same fold as the
//! impersonation check, every member of a colliding group tagged, computed from the current
//! members only, placeholder names never colliding, one linear pass.
//!
//! Grouping is transitive: two names that collide with a third through different folds are
//! tagged together, so a tagged member need not look the same as every other member of their
//! group. The tag tells members apart within one view; it is not proof of who someone is: a
//! four-character prefix of the member ID is about 20 bits, which a person can search for, so
//! a name that holds a tag's dot is always tagged itself rather than trusted. A member whose
//! name this computer cannot read (a private room's missing secret, a stand-in) never
//! collides. The user's own identity just after joining is such a stand-in until its sealed
//! nickname record arrives, so it is not tagged and the join notice waits for it.
//!
//! The block marked `//@@` is a VERBATIM copy of the web module's pure part, as
//! `visual_fold.rs` copies its items; `tests::copies_match_the_web_ui` fails when it drifts.
//! To update: re-copy the block. The desktop glue below it decides who is current and what a
//! member's ID text is.

#![allow(dead_code, clippy::all)]

use super::Chat;
use super::model::{Member, Room};
use super::visual_fold::comparison_folds;
use crate::rooms::work::WorkState;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

//@@ name_collision.rs
/// Between a name and its tag: `Ravon · 6TYP`.
pub const NAME_TAG_SEPARATOR: &str = " · ";

/// Whether `name` ends like a tagged name: a separator holding at least one
/// character that is neither a letter of any script, an ASCII digit nor a
/// space, then [`MIN_TAG_LEN`] to [`MAX_TAG_LEN`] tag characters (ASCII capitals
/// and digits, or capital letters of other scripts). Such a name is always
/// tagged, so a tag typed into a nickname cannot pass for a real one (see the
/// module documentation). Joiners, combining marks and format characters
/// ([`is_invisible_in_tag`]) are ignored, so one placed after or inside the tag
/// does not hide it.
///
/// A shape rather than a list of dot characters, which can never be complete:
/// `Ravon ․ Q7AB` (ONE DOT LEADER), `Ravon | Q7AB`, `Ravon : Q7AB` and a digit
/// that renders as a dot (`Ravon ٠ Q7AB`, ARABIC-INDIC DIGIT ZERO) all match.
/// A separator of spaces alone (`Bob 2024`, `John SMITH`) does not, nor does a
/// dot between letters (`Col·lectiu`) or a name in a script without case
/// (`李雷 2024`, `小明ABCD`). Best effort: a dot that is itself a letter
/// (U+1427, U+A78F) is not a separator, and only the common combining-mark
/// blocks are ignored.
pub fn looks_tagged(name: &str) -> bool {
    let name: String = name.chars().filter(|&c| !is_invisible_in_tag(c)).collect();
    let name = name.trim_end();
    let tag_char = |c: char| {
        c.is_ascii_uppercase() || c.is_ascii_digit() || (!c.is_ascii() && c.is_uppercase())
    };
    let body = name.trim_end_matches(tag_char);
    let tag_len = name[body.len()..].chars().count();
    let name_char = |c: char| c.is_uppercase() || c.is_lowercase() || c.is_ascii_digit();
    let separator = &body[body.trim_end_matches(|c: char| !name_char(c)).len()..];
    (MIN_TAG_LEN..=MAX_TAG_LEN).contains(&tag_len)
        && separator
            .chars()
            .any(|c| !c.is_alphabetic() && !c.is_ascii_digit() && !c.is_whitespace())
}

/// Joiners, format characters and combining marks: they draw nothing of their
/// own, so [`looks_tagged`] reads a name without them.
fn is_invisible_in_tag(c: char) -> bool {
    matches!(u32::from(c),
        0x00AD | 0x034F | 0x061C | 0x180E
        | 0x200B..=0x200F // zero-width space, ZWNJ, ZWJ, direction marks
        | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0x0300..=0x036F | 0x0483..=0x0489 | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF
        | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0xE0100..=0xE01EF
    )
}

/// Why the tag next to `name` is shown, as the end of a sentence: the
/// member dialog's "Shown as" line. The same choice as [`tag_tooltip`].
pub fn tag_reason(name: &str) -> &'static str {
    if looks_tagged(name) {
        "because this name ends in something that looks like an ID."
    } else {
        "because another member's name looks the same."
    }
}

/// The shortest tag shown. Lengthened for a group whose members share a prefix
/// this long (see [`NameTags::new`]).
pub const MIN_TAG_LEN: usize = 4;

/// The longest tag: a whole member ID ([`member_id_text`]).
pub const MAX_TAG_LEN: usize = 13;

/// Why a name another current member already uses ([`name_refused`]) cannot be
/// chosen, when joining or renaming. A plain reason, never an accusation: one
/// person may hold two identities, and still needs a name for each.
pub const NAME_TAKEN_REFUSAL: &str = "Someone in this room already uses this name, or one \
     that looks the same. Choose a different name.";

/// Shown once a join has gone ahead under a name another current member uses
/// all the same: two people can take one name at once, and the check that
/// refuses it is only in this app ([`NAME_TAKEN_REFUSAL`]). Informational.
pub const NAME_TAKEN_ON_JOIN: &str = "Someone in this room already uses your name; \
     others will see a short ID next to it. You can change your name in your \
     member info.";

/// The tooltip on a tag shown because another member's name looks the same.
pub const NAME_TAG_TOOLTIP: &str = "Start of this member's ID. Shown because \
     another member's name looks the same.";

/// The tooltip on a tag shown because the name itself ends like one
/// ([`looks_tagged`]), with or without another member using it.
pub const LOOKS_TAGGED_TOOLTIP: &str = "Start of this member's ID. Shown because \
     this name ends in something that looks like an ID.";

/// The tooltip for the tag shown next to `name`: why it is there.
pub fn tag_tooltip(name: &str) -> &'static str {
    if looks_tagged(name) {
        LOOKS_TAGGED_TOOLTIP
    } else {
        NAME_TAG_TOOLTIP
    }
}

/// The short member-ID tag each member whose name collides must show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameTags<K: Eq + Hash> {
    tags: HashMap<K, String>,
}

impl<K: Eq + Hash> Default for NameTags<K> {
    fn default() -> Self {
        NameTags {
            tags: HashMap::new(),
        }
    }
}

impl<K: Copy + Eq + Hash> NameTags<K> {
    /// The tags for `members`: each current member's id and the name they chose,
    /// or `None` for a member shown under a placeholder.
    ///
    /// `id_text` gives a member's full ID text; a tag is its first
    /// [`MIN_TAG_LEN`] characters, lengthened for the whole group (never for one
    /// member alone) until no two members of the group share a tag. It is called
    /// only for members whose name collides.
    pub fn new<'a>(
        members: impl IntoIterator<Item = (K, Option<&'a str>)>,
        id_text: impl Fn(K) -> String,
    ) -> Self {
        Self::from_folded(
            members.into_iter().filter_map(|(id, name)| {
                name.map(|name| (id, looks_tagged(name), fold_name(name)))
            }),
            id_text,
        )
    }

    /// [`Self::new`] from names already folded: each member's id, whether
    /// their name [`looks_tagged`], and its [`fold_name`]. Members shown under
    /// a placeholder are left out by the caller.
    pub fn from_folded<F: Eq + Hash>(
        members: impl IntoIterator<Item = (K, bool, [Option<F>; 2])>,
        id_text: impl Fn(K) -> String,
    ) -> Self {
        let mut ids: Vec<K> = Vec::new();
        let mut parent: Vec<usize> = Vec::new();
        // Whether the member's name looks like it already carries a tag.
        let mut forced: Vec<bool> = Vec::new();
        let mut seen: HashSet<K> = HashSet::new();
        // First member seen per fold; a later member with the same fold joins its group.
        let mut first: [HashMap<F, usize>; 2] = [HashMap::new(), HashMap::new()];
        for (id, looks_tagged, folds) in members {
            if !seen.insert(id) {
                continue;
            }
            if folds[0].is_none() {
                // Folds to nothing: matches nothing, as in the impersonation check.
                continue;
            }
            let at = ids.len();
            ids.push(id);
            parent.push(at);
            forced.push(looks_tagged);
            for (by_fold, fold) in first.iter_mut().zip(folds) {
                let Some(fold) = fold else { continue };
                match by_fold.entry(fold) {
                    Entry::Occupied(e) => union_groups(&mut parent, *e.get(), at),
                    Entry::Vacant(e) => {
                        e.insert(at);
                    }
                }
            }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in 0..ids.len() {
            let root = group_of(&mut parent, i);
            groups.entry(root).or_default().push(i);
        }
        let mut tags = HashMap::new();
        for members in groups
            .values()
            .filter(|g| g.len() > 1 || g.iter().any(|&i| forced[i]))
        {
            let texts: Vec<Vec<char>> = members
                .iter()
                .map(|&i| id_text(ids[i]).chars().collect())
                .collect();
            let len = unique_prefix_len(&texts);
            for (&i, text) in members.iter().zip(&texts) {
                tags.insert(ids[i], text.iter().take(len).collect());
            }
        }
        NameTags { tags }
    }

    /// The tag `id` must show next to their name, if their name collides.
    pub fn get(&self, id: K) -> Option<&str> {
        self.tags.get(&id).map(String::as_str)
    }

    /// Whether no member's name collides.
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
    }

    /// How many members are tagged.
    pub fn len(&self) -> usize {
        self.tags.len()
    }
}

/// The group `i` belongs to (union-find root), halving the path on the way.
fn group_of(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// Join the groups of `a` and `b`. The lower index becomes the root.
fn union_groups(parent: &mut [usize], a: usize, b: usize) {
    let (a, b) = (group_of(parent, a), group_of(parent, b));
    if a != b {
        parent[a.max(b)] = a.min(b);
    }
}

/// The shortest prefix length, at least [`MIN_TAG_LEN`], at which no two of
/// `texts` agree; the longest text's length when no prefix separates them.
fn unique_prefix_len(texts: &[Vec<char>]) -> usize {
    let longest = texts.iter().map(Vec::len).max().unwrap_or(0);
    let mut len = MIN_TAG_LEN.min(longest);
    while len < longest {
        let mut prefixes = HashSet::new();
        if texts
            .iter()
            .all(|t| prefixes.insert(&t[..len.min(t.len())]))
        {
            break;
        }
        len += 1;
    }
    len
}

/// `name` with its tag, for places that show a name as plain text (tooltips,
/// notifications, previews): `Ravon · 6TYP`, or `name` unchanged.
pub fn tagged(name: &str, tag: Option<&str>) -> String {
    match tag {
        Some(tag) => format!("{name}{NAME_TAG_SEPARATOR}{tag}"),
        None => name.to_owned(),
    }
}

/// The tags for a list whose authors may have left the room or changed their
/// names (the saved message history), by id and name. `people` are the room's
/// current members and the authors of what is listed, each with a name they
/// chose. A person's own names never collide with each other.
pub fn tags_by_name<'a, K: Copy + Eq + Hash>(
    people: impl IntoIterator<Item = (K, &'a str)>,
    id_text: impl Fn(K) -> String,
) -> HashMap<(K, &'a str), String> {
    let mut looks: Vec<(K, bool, [Option<String>; 2])> = Vec::new();
    let mut of_person: HashMap<K, Vec<usize>> = HashMap::new();
    let mut at: HashMap<(K, &'a str), usize> = HashMap::new();
    for (id, name) in people {
        if at.contains_key(&(id, name)) {
            continue;
        }
        let folds = fold_name(name);
        let own = of_person.entry(id).or_default();
        let same = own
            .iter()
            .copied()
            .find(|&i| folds_collide(&looks[i].2, &folds));
        let i = match same {
            Some(i) => {
                looks[i].1 |= looks_tagged(name);
                i
            }
            None => {
                looks.push((id, looks_tagged(name), folds));
                own.push(looks.len() - 1);
                looks.len() - 1
            }
        };
        at.insert((id, name), i);
    }
    let tags = NameTags::from_folded(
        looks
            .iter()
            .enumerate()
            .map(|(i, (_, tagged, folds))| (i, *tagged, folds.clone())),
        |i| id_text(looks[i].0),
    );
    at.into_iter()
        .filter_map(|(person, i)| Some((person, tags.get(i)?.to_owned())))
        .collect()
}

/// Both comparison folds of `name` ([`comparison_folds`]), `None` for one
/// that is empty. A name whose first fold is `None` matches nothing.
pub fn fold_name(name: &str) -> [Option<String>; 2] {
    comparison_folds(name).map(|fold| (!fold.is_empty()).then_some(fold))
}

/// Whether two names, folded with [`fold_name`], collide: either fold agrees.
pub fn folds_collide(a: &[Option<String>; 2], b: &[Option<String>; 2]) -> bool {
    a[0].is_some() && b[0].is_some() && (a[0] == b[0] || (a[1].is_some() && a[1] == b[1]))
}

/// Whether `candidate` folds to a name another current member already uses.
///
/// `me` is the member choosing the name: their own entry never counts, so
/// keeping or re-typing one's own name does not warn. Members shown under a
/// placeholder (`None`) never count either.
pub fn name_taken_by_another<'a, K: Copy + Eq>(
    candidate: &str,
    me: Option<K>,
    members: impl IntoIterator<Item = (K, Option<&'a str>)>,
) -> bool {
    let mine = fold_name(candidate);
    mine[0].is_some()
        && members.into_iter().any(|(id, name)| {
            Some(id) != me && name.is_some_and(|name| folds_collide(&mine, &fold_name(name)))
        })
}

/// The form the room's moderator bot compares names in, `None` when nothing is
/// left: lower case, a few Cyrillic look-alikes folded, and everything that is
/// not a letter or a digit dropped, so `scott_d`, `Scott D.` and `scottd` are
/// one name. The bot warns and then bans the later holder of a name, so a name
/// it would match must never be offered as free.
///
/// A copy of `comparable` in freenet/river-moderator (`src/impersonation.rs`,
/// with `normalize` in `src/name_guard.rs`); keep the two the same.
pub fn moderator_fold(name: &str) -> Option<String> {
    let folded: String = name
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            '\u{0430}' => 'a',
            '\u{0435}' => 'e',
            '\u{043E}' => 'o',
            '\u{0440}' => 'p',
            '\u{0441}' => 'c',
            '\u{0445}' => 'x',
            '\u{0443}' => 'y',
            '\u{0456}' => 'i',
            '\u{0458}' => 'j',
            c => c,
        })
        .filter(|c| c.is_alphanumeric())
        .collect();
    (!folded.is_empty()).then_some(folded)
}

/// Everything [`name_refused`] compares a name by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameFolds {
    /// [`fold_name`]: how the name looks to a reader.
    pub looks: [Option<String>; 2],
    /// [`moderator_fold`]: what the moderator bot takes it for.
    pub moderator: Option<String>,
}

impl NameFolds {
    pub fn of(name: &str) -> Self {
        NameFolds {
            looks: fold_name(name),
            moderator: moderator_fold(name),
        }
    }

    fn moderator_match(&self, other: &NameFolds) -> bool {
        self.moderator.is_some() && self.moderator == other.moderator
    }

    fn same_name(&self, other: &NameFolds) -> bool {
        self.moderator_match(other) || folds_collide(&self.looks, &other.looks)
    }

    /// Whether a member now called `current` (`None`: not in the room, or no
    /// name yet) would newly take `other`'s name by choosing this one. Someone
    /// who shares `other`'s name already takes nothing by keeping it, but may
    /// not go from a look-alike to a name the moderator bot matches.
    fn takes(&self, current: Option<&NameFolds>, other: &NameFolds) -> bool {
        if self.moderator_match(other) {
            !current.is_some_and(|c| c.moderator_match(other))
        } else {
            self.same_name(other) && !current.is_some_and(|c| c.same_name(other))
        }
    }
}

/// Whether `me` (`None` before joining) may not choose `candidate`, because
/// another current member uses that name: it looks the same to a reader, or the
/// moderator bot would take it for the same. `me`'s own entry never counts, and
/// a name `me` already shares with someone may be kept. `members` are the
/// current members who chose a name.
pub fn name_refused<'a, K: Copy + Eq>(
    candidate: &NameFolds,
    me: Option<K>,
    members: impl Iterator<Item = (K, &'a NameFolds)> + Clone,
) -> bool {
    let current = members
        .clone()
        .find(|(id, _)| Some(*id) == me)
        .map(|(_, folds)| folds);
    members
        .filter(|(id, _)| Some(*id) != me)
        .any(|(_, other)| candidate.takes(current, other))
}

/// A member's full ID text: the RFC 4648 base32 of the little-endian bytes of
/// the 64-bit id, unpadded. Its first eight characters are the "Member ID" the
/// UI shows; the rest separate two members whose shown IDs are the same.
pub fn member_id_text(id: i64) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let bytes = id.to_le_bytes();
    let mut out = String::with_capacity(13);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for b in bytes {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((acc >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((acc << (5 - bits)) & 31) as usize]));
    }
    out
}

// ---------------------------------------------------------------------------
// Desktop glue.
// ---------------------------------------------------------------------------

/// The text a member's tag is cut from: River's member ID in base32 ([`member_id_text`]),
/// whose first eight characters are the "Member ID" the member dialog shows (`uid`). A member
/// whose `uid` is not that (example rooms number their members) is tagged from `uid`.
fn id_text(m: &Member) -> String {
    let full = member_id_text(m.full_id);
    if full.starts_with(m.uid.as_str()) {
        full
    } else {
        m.uid.clone()
    }
}

/// Set every member's [`Member::tag`] from the names current members chose
/// ([`Member::named`]). For a room built without River state (the example rooms) and for a
/// local rename the node has not confirmed yet; a room read from the node is tagged from its
/// state, newcomers included (`rooms::room::LiveRoom::view`).
pub(crate) fn tag_members(members: &mut [Member]) {
    let texts: HashMap<i64, String> = members.iter().map(|m| (m.full_id, id_text(m))).collect();
    let tags = NameTags::new(
        members
            .iter()
            .map(|m| (m.full_id, m.named.then_some(m.nickname.as_str()))),
        |id| {
            texts
                .get(&id)
                .cloned()
                .unwrap_or_else(|| member_id_text(id))
        },
    );
    for m in members.iter_mut() {
        m.tag = tags.get(m.full_id).map(str::to_owned);
    }
}

/// Whether the member `me` (`None` before joining) may not choose `candidate`, because another
/// of the current members in `names` uses that name ([`name_refused`]).
pub(crate) fn nickname_refused<'a>(
    candidate: &str,
    me: Option<i64>,
    names: impl IntoIterator<Item = (i64, Option<&'a str>)>,
) -> bool {
    let folded: Vec<(i64, NameFolds)> = names
        .into_iter()
        .filter_map(|(id, name)| Some((id, NameFolds::of(name?))))
        .collect();
    name_refused(
        &NameFolds::of(candidate),
        me,
        folded.iter().map(|(id, folds)| (*id, folds)),
    )
}

/// Why the user can't rename themselves to `candidate` in `room`, if another current member
/// uses that name.
pub(crate) fn rename_refusal(candidate: &str, room: &Room) -> Option<String> {
    let me = room.member(room.me).map(|m| m.full_id);
    nickname_refused(candidate, me, room.names_in_use()).then(|| NAME_TAKEN_REFUSAL.to_owned())
}

/// Whether `candidate`, the name the member `me` joined with, folds to a name another current
/// member chose: the join notice. Counts the same current members the
/// tags do ([`Room::names_in_use`]: the members who chose a name and the newcomers who have
/// not written yet), so the notice and the tags never disagree about who is here.
pub(crate) fn name_taken(candidate: &str, me: Option<i64>, room: &Room) -> bool {
    name_taken_by_another(candidate, me, room.names_in_use())
}

impl Chat {
    /// Decide, once per join, whether the name the user joined a room with is already in use
    /// there (freenet/river#1213, the notice on join). A join is decided when the room is in
    /// the list and the user's own nickname record is in it: before that the user's identity
    /// is a placeholder (see `LiveRoom::current_names`) and the other members may not be
    /// known. The check counts the same current members the tags do, never the user's own
    /// entry. It runs once per join: the room is then no longer pending, so a later sync, or
    /// another member taking the name afterwards, cannot show the notice, and a dismissed
    /// notice stays dismissed.
    ///
    /// The marks end with the join they belong to. [`Chat::set_rooms`] runs this after every
    /// change to the list, and a complete list that no longer holds a room takes that room's
    /// notice and its pending mark, except for a room a finished join in `work` names, which may
    /// still be on its way into the list. Renaming oneself in the room, leaving it
    /// ([`Chat::forget_join_name`]) or joining it again ([`Chat::show_work`]) also ends them. A
    /// join that found the user already a member never marks the room: it chose no name.
    pub(super) fn check_join_names(&mut self) {
        if self.join_name_pending.is_empty() && self.join_name_notices.is_empty() {
            return;
        }
        let decided: Vec<(String, bool)> = self
            .join_name_pending
            .iter()
            .filter_map(|key| {
                let room = self.rooms.iter().find(|r| &r.key == key)?;
                let me = room.member(room.me).filter(|m| m.named)?;
                Some((
                    key.clone(),
                    name_taken(&me.nickname, Some(me.full_id), room),
                ))
            })
            .collect();
        for (key, taken) in decided {
            self.join_name_pending.remove(&key);
            if taken {
                self.join_name_notices.insert(key);
            }
        }
        if self.full_list {
            let rooms = &self.rooms;
            let work = &self.work;
            self.join_name_notices
                .retain(|k| rooms.iter().any(|r| &r.key == k));
            self.join_name_pending.retain(|k| {
                rooms.iter().any(|r| &r.key == k)
                    || work
                        .iter()
                        .any(|w| matches!(&w.state, WorkState::Done { room } if room == k))
            });
        }
    }

    /// Forget the join-name check and notice of the room keyed `key`: the user renamed
    /// themselves there or left it.
    pub(super) fn forget_join_name(&mut self, key: &str) {
        self.join_name_pending.remove(key);
        self.join_name_notices.remove(key);
    }

    /// Whether the room keyed `key` shows the notice that the name joined with is in use.
    pub fn join_name_notice(&self, key: &str) -> bool {
        self.join_name_notices.contains(key)
    }

    /// Dismiss the notice of the room keyed `key`.
    pub fn dismiss_join_name_notice(&mut self, key: &str) {
        self.join_name_notices.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `//@@` block is a verbatim copy of the web UI's; this fails when the web copy
    /// changes or moves, so the two cannot drift apart silently.
    #[test]
    fn copies_match_the_web_ui() {
        let unix = |s: &str| s.replace("\r\n", "\n");
        let web = unix(include_str!("../../../../ui/src/util/name_collision.rs"));
        let mine = unix(include_str!("name_tags.rs"));
        // The web's pure part: from its first item to the glue's banner.
        let start = web
            .find("/// Between a name and its tag")
            .expect("the web's first pure item");
        let end = web
            .find("\n// ---------------------------------------------------------------------------\n// Web UI glue")
            .expect("the web's glue banner");
        let web_block = web[start..end].trim_end();
        let body = mine.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        let mut checked = 0;
        for chunk in body.split("//@@ ").skip(1) {
            let (file, item) = chunk.split_once('\n').expect("a marker line");
            assert_eq!(file.trim(), "name_collision.rs");
            let item = item
                .split("\n// ------------------------------------------------------------")
                .next()
                .unwrap()
                .trim_end();
            assert!(
                item == web_block,
                "the copy of the web UI's name_collision.rs pure part no longer matches it \
                 exactly; re-copy the block"
            );
            checked += 1;
        }
        assert_eq!(checked, 1);
    }

    fn member(id: u32, name: &str) -> Member {
        Member::new(id, name, super::super::model::Role::Member)
    }

    /// The desktop glue: members who chose a name and collide are tagged; a stand-in
    /// (`named` false) never collides; an example member is tagged from its `uid`, a member
    /// read from River from the start of its base32 Member ID.
    #[test]
    fn tag_members_tags_only_chosen_colliding_names() {
        let mut ms = vec![member(1, "Ravon"), member(2, "RAV0N"), member(3, "Lea")];
        let mut standin = member(4, "Ravon");
        standin.named = false;
        ms.push(standin);
        let mut river = member(5, "Lea");
        river.full_id = 0x1234_5678_9abc_def0;
        river.uid = member_id_text(river.full_id)[..8].to_owned();
        ms.push(river);
        tag_members(&mut ms);
        assert_eq!(ms[0].tag.as_deref(), Some("1"));
        assert_eq!(ms[1].tag.as_deref(), Some("2"));
        assert_eq!(ms[3].tag, None, "a stand-in name never collides");
        let lea_river = ms[4].tag.clone().expect("Lea collides with Lea");
        assert!(ms[4].uid.starts_with(&lea_river));
        assert_eq!(lea_river.len(), MIN_TAG_LEN);
        assert!(ms[2].tag.is_some());
    }

    /// A group whose members' IDs share more than four characters gets a tag long enough to
    /// tell them apart, the same length for the whole group; a member whose name is unique
    /// stays untagged.
    #[test]
    fn tag_members_lengthens_a_tag_for_a_group_sharing_a_prefix() {
        // Equal but for the top byte: the first ten characters of the ID text agree.
        let ids = [
            0x0100_0000_0000_0042_i64,
            0x0200_0000_0000_0042,
            0x0300_0000_0000_0042,
        ];
        let mut ms: Vec<Member> = ids
            .iter()
            .enumerate()
            .map(|(i, &full)| {
                let mut m = member(i as u32 + 1, "Twin");
                m.full_id = full;
                m.uid = member_id_text(full)[..8].to_owned();
                m
            })
            .collect();
        ms.push(member(9, "Alone"));
        tag_members(&mut ms);
        let tags: Vec<String> = ms[..3].iter().map(|m| m.tag.clone().unwrap()).collect();
        assert!(tags.iter().all(|t| t.len() > MIN_TAG_LEN), "{tags:?}");
        assert!(tags.iter().all(|t| t.len() == tags[0].len()), "{tags:?}");
        assert_eq!(tags.iter().collect::<HashSet<_>>().len(), 3);
        for (m, t) in ms.iter().zip(&tags) {
            assert!(member_id_text(m.full_id).starts_with(t.as_str()));
        }
        assert_eq!(ms[3].tag, None);
    }

    /// A member whose `uid` is not the start of their ID text (an example room's member) is
    /// tagged from the `uid`, lengthened the same way.
    #[test]
    fn tag_members_falls_back_to_the_uid_when_it_is_not_the_id_text() {
        let mut ms = vec![member(1, "Ravon"), member(2, "ravon")];
        ms[0].uid = "ABCDEFG1".into();
        ms[1].uid = "ABCDEFG2".into();
        assert!(!member_id_text(ms[0].full_id).starts_with("ABCDEFG1"));
        tag_members(&mut ms);
        assert_eq!(ms[0].tag.as_deref(), Some("ABCDEFG1"));
        assert_eq!(ms[1].tag.as_deref(), Some("ABCDEFG2"));
    }

    /// A name that imitates a tag, with the separator's dot or one that looks like it, is
    /// itself tagged, even alone, so it never reads as another member's tagged name.
    #[test]
    fn a_name_imitating_a_tag_is_tagged_itself() {
        let mut ms = vec![
            member(1, "Moralchad"),
            member(2, "MORALCHAD"),
            member(3, "Moralchad \u{b7} 71XX"),
            member(4, "Moralchad \u{2022} 71XX"),
            member(5, "Ravon \u{b7} Q7AB"),
            member(6, "Lea"),
        ];
        tag_members(&mut ms);
        for i in 2..5 {
            assert!(ms[i].tag.is_some(), "{} is tagged", ms[i].nickname);
        }
        assert_eq!(ms[5].tag, None);
        assert_eq!(ms[4].shown_name(), "Ravon \u{b7} Q7AB \u{b7} 5");
        assert_ne!(ms[2].shown_name(), ms[0].shown_name());
        assert!(
            ms[2]
                .shown_name()
                .starts_with("Moralchad \u{b7} 71XX \u{b7} ")
        );
    }

    /// The separators are spelled out here, independent of the rule's own list: a lone member
    /// whose name ends like a tag is tagged (forced); a name that does not, is not.
    #[test]
    fn a_lone_name_that_ends_like_a_tag_is_tagged_and_other_names_are_not() {
        let tagged = |name: &str| {
            let mut ms = vec![member(1, name)];
            tag_members(&mut ms);
            ms[0].tag.is_some()
        };
        for sep in [
            " \u{2024} ",
            " \u{2e33} ",
            " \u{25cf} ",
            " \u{0660} ",
            "\u{0660}",
            " \u{06f0} ",
            "_",
            " \u{ff0e} ",
            " | ",
            " : ",
            " \u{b7} ",
            " \u{2022} ",
        ] {
            let name = format!("Ravon{sep}Q7AB");
            assert!(tagged(&name), "{name:?} reads as tagged");
        }
        // A joiner, a combining mark or a space after the tag does not hide it.
        for name in [
            "Ravon \u{b7} Q7\u{0410}\u{0412}\u{200d}",
            "Ravon \u{b7} Q7AB\u{0301}",
            "Ravon \u{b7} Q7AB ",
        ] {
            assert!(tagged(name), "{name:?} reads as tagged");
        }
        for name in [
            "Ravon Q7AB",
            "Col\u{b7}lectiu",
            "\u{30de}\u{30ea}\u{30aa}\u{30fb}\u{30eb}\u{30a4}\u{30fc}\u{30b8}",
            "Ravon \u{b7} Q7A",
            "Ravon \u{b7} q7ab",
            "\u{674e}\u{96f7} 2024",
            "\u{0645}\u{062d}\u{0645}\u{062f} 2024",
            "\u{5c0f}\u{660e}ABCD",
        ] {
            assert!(!tagged(name), "{name:?} does not read as tagged");
        }
    }

    fn room_of(members: Vec<Member>, silent: &[(i64, &str)]) -> Room {
        let mut room = super::super::example::data().rooms.remove(0);
        room.members = members;
        room.silent_names = silent.iter().map(|(i, n)| (*i, (*n).to_owned())).collect();
        room
    }

    /// The rename notice ignores your own current name and stand-ins, and counts a newcomer
    /// who has not written, as the tags do.
    #[test]
    fn name_taken_ignores_you_and_stand_ins() {
        let mut ms = vec![member(1, "Sam"), member(2, "Jo")];
        ms[1].named = false;
        let room = room_of(ms, &[(7, "Kit")]);
        assert!(!name_taken("sam", Some(1), &room), "your own name");
        assert!(name_taken("sam", Some(2), &room));
        assert!(
            !name_taken("jo", Some(1), &room),
            "a stand-in is not a name"
        );
        assert!(
            name_taken("KIT", Some(1), &room),
            "a silent newcomer's name is in use"
        );
        assert!(
            !name_taken("kit", Some(7), &room),
            "a newcomer's own name is not"
        );
    }

    /// `src` as production code: `#[cfg(test)]` items and full-line `//` comments (doc
    /// comments included) removed, so a needle cannot be satisfied by a test or a comment that
    /// spells it out. A test item ends at its closing brace in the attribute's own column (as
    /// rustfmt writes it), or on its first line when that ends in `;` (`mod tests;`). A comment
    /// after code on the same line is kept.
    fn production_code(src: &str) -> String {
        let mut out = String::new();
        let mut lines = src.lines();
        while let Some(line) = lines.next() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("#[cfg(test)]") {
                let indent = &line[..line.len() - trimmed.len()];
                // The item's first line decides: ending in `;` it is the whole item;
                // otherwise it runs to the closing brace in the attribute's column.
                let mut first = true;
                for item in lines.by_ref() {
                    if item.trim_start().starts_with("#[") {
                        continue;
                    }
                    if first && item.trim_end().ends_with(';') {
                        break;
                    }
                    first = false;
                    if item.starts_with(&format!("{indent}}}")) {
                        break;
                    }
                }
                continue;
            }
            if trimmed.starts_with("//") {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    fn squashed(s: &str) -> String {
        s.split_whitespace().collect()
    }

    /// The scrape pins read production code only and count each needle exactly.
    #[test]
    fn the_pins_read_production_code_only() {
        let src = [
            "fn real() { shown(m.tag); }",
            "// shown(m.tag);",
            "/// shown(m.tag);",
            "#[cfg(test)]",
            "mod tests {",
            "    fn t() { shown(m.tag); }",
            "}",
            "#[cfg(test)]",
            "mod more_tests;",
            "fn also() { shown(m.tag); }",
            "impl X {",
            "    #[cfg(test)]",
            "    fn only_in_tests(&self) {",
            "        shown(m.tag);",
            "    }",
            "    fn kept(&self) { shown(m.tag); }",
            "}",
        ]
        .join("\n");
        let code = production_code(&src);
        assert_eq!(
            squashed(&code).matches("shown(m.tag);").count(),
            3,
            "{code}"
        );
        assert!(!code.contains("mod tests") && !code.contains("only_in_tests"));
        assert!(code.contains("fn kept"));
    }

    /// Every desktop surface that names a member shows the tag (freenet/river#1213). Behaviour
    /// is tested where a surface has a seam (`chat/tests.rs`, `rooms/room_tests.rs`); this pins
    /// the rest. Each needle is the line that puts the tagged name on screen, with how many
    /// times the file's production code holds it: deleting one of several sites fails too.
    #[test]
    fn the_tag_is_wired_into_every_name_surface() {
        let files: &[(&str, &str, &[(&str, usize)])] = &[
            (
                "conversation.rs",
                include_str!("conversation.rs"),
                &[
                    (
                        "super::view::id_tag(format!(\"author-id-tag-{}\",first.key),",
                        1,
                    ),
                    ("letauthor=plan.shown_name(room,reply.author);", 1),
                    (".map(|id|plan.shown_name(room,*id))", 1),
                    ("room.shown_name(m.author)", 1),
                    ("ifletSome(tag)=&c.tag{item.description(tag.clone())", 1),
                    ("a.tag.hash(&muth);", 1),
                ],
            ),
            (
                "view.rs",
                include_str!("view.rs"),
                &[
                    (
                        "id_tag(format!(\"member-id-tag-{}\",m.id),&m.nickname,t,p)",
                        1,
                    ),
                    ("room.shown_name(m.author)", 1),
                    ("m.tag.hash(&muth);", 1),
                ],
            ),
            (
                "member_modal.rs",
                include_str!("member_modal.rs"),
                &[
                    (".key(\"member-info-id-tag\")", 1),
                    ("(_,Some(t))=>t.shown_name(),", 1),
                    ("label(owner.shown_name(),", 1),
                    ("label(i.shown_name(),", 1),
                ],
            ),
            (
                "details.rs",
                include_str!("details.rs"),
                &[("label(owner.shown_name(),", 1)],
            ),
            (
                "overview.rs",
                include_str!("overview.rs"),
                &[("room.shown_name(m.author)", 1)],
            ),
            (
                "dm_view.rs",
                include_str!("dm_view.rs"),
                &[("model::Member::shown_name", 1)],
            ),
            (
                "dm_picker.rs",
                include_str!("dm_picker.rs"),
                &[("clean_name(&m.shown_name())", 1)],
            ),
            (
                "dm_archive.rs",
                include_str!("dm_archive.rs"),
                &[
                    ("(0,member.shown_name())", 1),
                    (".map(|m|m.shown_name())", 1),
                ],
            ),
            (
                "switcher.rs",
                include_str!("switcher.rs"),
                &[("m.shown_name(),", 1)],
            ),
            (
                "search.rs",
                include_str!("search.rs"),
                &[("m.shown_name()", 1), ("&m.tag", 1)],
            ),
            (
                "mention.rs",
                include_str!("mention.rs"),
                &[("tag:m.tag.clone(),", 1)],
            ),
            (
                "notify.rs",
                include_str!("../notify.rs"),
                &[
                    (
                        "tidy_tagged(&room.shown_name(shown.author),AUTHOR_CHARS)",
                        1,
                    ),
                    ("tidy_tagged(&d.peer_name,AUTHOR_CHARS)", 1),
                ],
            ),
            (
                "rooms/room.rs",
                include_str!("../rooms/room.rs"),
                &[
                    ("m.tag=tags.get(m.full_id).map(str::to_owned);", 1),
                    ("self.render_md(w,&tags)", 1),
                    ("tags.get(m.message.author.0.0)", 1),
                    (
                        "self.shown_member_name(id,tags.get_or_init(||self.current_name_tags()))",
                        1,
                    ),
                    (
                        "self.shown_member_name(peer,tags.get_or_init(||self.current_name_tags()))",
                        1,
                    ),
                ],
            ),
        ];
        let mut wrong = Vec::new();
        for (name, src, needles) in files {
            let code = squashed(&production_code(src));
            for (needle, count) in *needles {
                let found = code.matches(&squashed(needle)).count();
                if found != *count {
                    wrong.push(format!(
                        "{name}: the name-tag wiring `{needle}` is held {found} times, expected {count}"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The other direction: how many times each file's production code reads a member's bare
    /// name (`.nickname`). A new read is a new place a name may be drawn without its tag, so
    /// it must be classified here: either it is not a surface (a hash, a fold, a wire value,
    /// the nickname editor) or the tag is added beside it.
    #[test]
    fn bare_name_reads_are_each_classified() {
        // Each file's count, and what its reads are. None draws a name without its tag.
        let allowed: &[(&str, usize)] = &[
            // 366 the plan's bare-name lookup, used for the author line whose tag is drawn
            // beside it (`author-id-tag-`) and for the reply wire; 621 a hash; 795 the avatar's
            // initials; 873 the author line's name; 900 the name `id_tag` picks its tooltip by.
            ("conversation.rs", 5),
            // The create and join form's nickname field.
            ("discover.rs", 1),
            // 279 the member search matches the bare name; 324 a hash.
            ("member_list.rs", 2),
            // 91-109 the impersonation check on bare names; 164 a hash; 228-264 the nickname
            // editor (`chat.nickname`); 586 the ban confirmation, which names the member by
            // their ID as well; 783 the dialog title, with its `member-info-id-tag` beside it;
            // the "Shown as" line's reason, picked by the bare name (`tag_reason`).
            ("member_modal.rs", 11),
            // 78-79 the bare name the mention is written with, which carries no tag (a mention
            // is a wire value); the popup shows the tag as the candidate's description.
            ("mention.rs", 2),
            // The name saved with a message, which `tag_history` tags, and the members' names it
            // is compared with.
            ("message_history.rs", 2),
            // The nickname editor and the create and join form (925-932, 1883-2201, 2242-2650),
            // the same form asking for another nickname for a join (`rejoin`), and 1400 the reply
            // wire measure, which measures what is sent (the bare name).
            ("mod.rs", 24),
            // 141 `Member::shown_name` itself, 504 the "Unknown" stand-in of
            // `Room::shown_name`, 518 `Room::names_in_use`.
            ("model.rs", 3),
            // `tag_members` and the join check, which compare bare names.
            ("name_tags.rs", 2),
            // 165, 189 the name a mention is written with in the text that is sent or stored
            // (a wire value); 249 `LiveRoom::member_name`'s bare lookup; 707 and 827 build
            // `Member::nickname`, the bare name every surface pairs with `Member::tag`; 862,
            // 874, 886 the bare-name map the messages' authors are read from; 1113 the join line,
            // which wraps it in `tagged`; 1047 the chosen names the tags are computed from; the
            // newcomers' names for the sponsor prompt and markers, wrapped in `tagged`.
            ("rooms/room.rs", 11),
            // A hash of what the search shows.
            ("search.rs", 1),
            // The member items the switcher matches on; the row shows `m.shown_name()`.
            ("switcher.rs", 1),
            // 313-424 the create and join form's nickname field; 1468 a hash; 1500 the member
            // row's name, with `member-id-tag-` beside it, and the same name picking that tag's
            // tooltip; 1510 the unnamed check.
            ("view.rs", 12),
        ];
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/chat");
        let mut found: Vec<(String, usize)> = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name.contains("tests") {
                continue;
            }
            let code = production_code(&std::fs::read_to_string(&path).unwrap());
            let n = code
                .match_indices(".nickname")
                .filter(|(i, _)| {
                    !code[i + ".nickname".len()..]
                        .starts_with(|c: char| c.is_alphanumeric() || c == '_')
                })
                .count();
            if n > 0 {
                found.push((name, n));
            }
        }
        // Outside chat/: the node-side room view and the notifications, which build names too.
        for rel in ["rooms/room.rs", "notify.rs"] {
            let path = format!("{}/src/{rel}", env!("CARGO_MANIFEST_DIR"));
            let code = production_code(&std::fs::read_to_string(&path).unwrap());
            let n = code
                .match_indices(".nickname")
                .filter(|(i, _)| {
                    !code[i + ".nickname".len()..]
                        .starts_with(|c: char| c.is_alphanumeric() || c == '_')
                })
                .count();
            if n > 0 {
                found.push((rel.to_owned(), n));
            }
        }
        found.sort();
        let found: Vec<(&str, usize)> = found.iter().map(|(n, c)| (n.as_str(), *c)).collect();
        assert_eq!(found, allowed, "{found:#?}");
    }
}
