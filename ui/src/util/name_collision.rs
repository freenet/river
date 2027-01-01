//! A short member-ID tag next to names that two or more current members share
//! (freenet/river#1213).
//!
//! River nicknames are not unique, and a message is shown under its author's
//! nickname, so two members both called `Ravon` look identical everywhere a
//! name renders. The impersonation check in [`crate::util::confusable`] only
//! fires for a name that folds onto the owner's or a deputy's, on purpose. This
//! module covers the ordinary case: when two or more current members' names
//! fold together, EVERY one of them is shown with a short prefix of their member
//! ID, e.g. `Ravon · 6TYP`. It is the start of the same "Member ID" the
//! member-info dialog already shows.
//!
//! ## What a tag does and does not prove
//!
//! A member ID is derived from the member's key. A four-character tag is about
//! 20 bits of it, so a member who wants a particular tag can generate keys
//! until one matches, in seconds. A tag tells apart the members shown under one
//! name in one view: within a colliding group the tags are lengthened until no
//! two are the same. It is not proof of identity.
//!
//! A member can also type something that looks like a tag into their own
//! nickname (`Ravon · Q7AB`). Such a name does not fold onto `Ravon`, so it
//! would otherwise show untagged and match a real tagged `Ravon` character for
//! character wherever names render as plain text. So a name that ENDS like a
//! tagged name is always tagged: it renders as `Ravon · Q7AB · XXXX`. "Ends
//! like a tagged name" is a shape, not a list of dots ([`looks_tagged`]): a
//! separator holding a character that is not a letter, an ASCII digit or a
//! space (`·`, `•`, `|`, `:`, `-`, `_`, any dot), then 4 to 13 capital letters
//! or digits. An innocent name of that shape (`Bob-2024`, `name_2024`) is
//! tagged too, with a tooltip saying why ([`tag_tooltip`]); a name with a dot
//! inside it (`Col·lectiu`, `ジョン・スミス`) is not. Detecting a forgery by its
//! shape is best effort. A former member's old messages are
//! not tagged at all (see "From the current member set only" below), so a
//! departed member's `Ravon · Q7AB` still renders bare on their old messages.
//!
//! ## Rules
//!
//! * **Same fold as the impersonation check.** Two names collide when they agree
//!   under either of [`crate::util::confusable::comparison_folds`]: case,
//!   look-alike letters, stripped accents and removed spaces. A look-alike gets
//!   the tag as surely as an exact copy does. Look-alikes the fold does not
//!   cover (`Ravon2`, `Ravon_`) are not tagged, as they are not flagged by the
//!   impersonation check.
//! * **Groups are transitive.** Members are joined into a group when either fold
//!   matches, and groups join through shared members. So `lan` and `ian` are
//!   both tagged when an `Ian` is present (`lan` matches `Ian` under the visual
//!   fold, `ian` under the case fold) even though they match neither fold of
//!   each other. A tagged member may not look like every other member tagged
//!   with them.
//! * **Symmetric.** Every member of a colliding group is tagged, so the tag
//!   never suggests that one holder of the name is the real one. Which member
//!   took the name first is not something peers can agree on.
//! * **From the current member set only.** Computed from the current state, so
//!   a tag disappears as soon as the collision does (a member leaves, is pruned
//!   or renames). Nothing is stored. A former member's old messages show no
//!   tag, and neither does a reply quote whose original is gone: the quote
//!   carries only the name its author had when the reply was written.
//! * **Unchosen names never collide.** A member with no record yet (`Unknown`),
//!   a nickname this viewer cannot decrypt (`[Encrypted: …]`) or one that
//!   sanitises to nothing (`Unnamed`) shows a placeholder that is a function of
//!   the room's sync state, not something the member chose. During a sync gap a
//!   dozen members show the same placeholder at once; tagging all of them would
//!   light the whole member list up with IDs for a state that fixes itself, and
//!   the tag would then mean nothing when it matters. Callers pass `None` for
//!   such a member. A generated handle (`Amber Worm`) IS a real name that
//!   readers see, so two members holding the same one are tagged. A room viewed
//!   through a public link is read with no room secrets, so there only names
//!   stored in the clear can collide.
//! * **Linear.** One pass folds each name once and joins members through two
//!   hash maps (one per fold), so a 2000-member room costs 2000 folds, not
//!   2000² comparisons.
//!
//! The pure parts of this file are copied verbatim into the desktop app
//! (`apps/river-app/src/chat/name_tags.rs`), whose `copies_match_the_web_ui`
//! test fails when a copy drifts.

use crate::util::confusable::comparison_folds;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::{admissible, AuthorizedMemberInfo, MemberInfoV1};
use river_core::room_state::ChatRoomStateV1;
use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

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
// Web UI glue (not copied to the desktop app).
// ---------------------------------------------------------------------------

/// The record [`MemberInfoV1::canonical`] picks for each member, found in one
/// pass. `canonical` scans every record for one member, so calling it for each
/// of N members costs N²; the stored state holds at most one record per member
/// after `dedup_to_canonical`, so a member with one record needs no ranking, and
/// `canonical` is asked only when a member has several.
///
/// [`MemberInfoV1::canonical`]: river_core::room_state::member_info::MemberInfoV1::canonical
struct CanonicalRecords<'a> {
    member_info: &'a MemberInfoV1,
    by_id: HashMap<MemberId, (usize, &'a AuthorizedMemberInfo)>,
}

impl<'a> CanonicalRecords<'a> {
    fn new(member_info: &'a MemberInfoV1) -> Self {
        let mut by_id: HashMap<MemberId, (usize, &AuthorizedMemberInfo)> = HashMap::new();
        for info in &member_info.member_info {
            by_id
                .entry(info.member_info.member_id)
                .and_modify(|(n, _)| *n += 1)
                .or_insert((1, info));
        }
        CanonicalRecords { member_info, by_id }
    }

    fn get(&self, id: MemberId) -> Option<&'a AuthorizedMemberInfo> {
        match self.by_id.get(&id)? {
            (1, info) => admissible(info).then_some(*info),
            _ => self.member_info.canonical(id),
        }
    }
}

/// The name `record`'s member chose, as this viewer renders it, with its
/// [`NameFolds`], or `None` when they are shown under a placeholder: no
/// `member_info` record (`Unknown`), a nickname this viewer cannot decrypt
/// (`[Encrypted: …]`), or one that sanitises to nothing (`Unnamed`). Decided
/// from the state, never by matching the placeholder's text, so a member who
/// types `Unknown` still has a name.
fn chosen_name(
    record: Option<&AuthorizedMemberInfo>,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<(String, NameFolds)> {
    let sealed = &record?.member_info.preferred_nickname;
    let raw = crate::util::ecies::unseal_bytes_with_secrets(sealed, secrets).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    let name = crate::util::display_name::sanitize_display_name(&raw);
    // The sanitiser shows a name with nothing visible in it as `Unnamed`. Only
    // then is the raw name folded too, to tell that placeholder from a member
    // who typed `Unnamed`; every other name is folded once.
    if name == crate::util::display_name::UNNAMED && fold_name(&raw)[0].is_none() {
        return None;
    }
    let folds = NameFolds::of(&name);
    folds.looks[0].is_some().then_some((name, folds))
}

/// One current member as [`RoomNames`] holds them.
#[derive(Debug)]
struct NamedMember {
    id: MemberId,
    /// The name they chose and its folds; `None` under a placeholder.
    name: Option<(String, NameFolds)>,
}

/// A room's current members, the names they chose and their [`NameTags`],
/// built once per room state by [`room_names`] and shared by every surface.
#[derive(Debug)]
pub(crate) struct RoomNames {
    members: Vec<NamedMember>,
    tags: Rc<NameTags<MemberId>>,
}

/// Equal only to itself: a build is shared by [`room_names`] until the state
/// it was built from changes, so a prop holding one re-renders exactly when a
/// new build replaces it.
impl PartialEq for RoomNames {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl RoomNames {
    /// The current members, owner first, then the members list, then the
    /// newcomers, each with the name they chose (`None` under a placeholder).
    pub(crate) fn names(&self) -> impl Iterator<Item = (MemberId, Option<&str>)> {
        self.members
            .iter()
            .map(|m| (m.id, m.name.as_ref().map(|(name, _)| name.as_str())))
    }

    /// How many current members the room has.
    pub(crate) fn len(&self) -> usize {
        self.members.len()
    }

    /// The tags, shared: cloning is a reference count.
    pub(crate) fn tags(&self) -> Rc<NameTags<MemberId>> {
        Rc::clone(&self.tags)
    }

    /// Whether `candidate`, typed by `me` (`None` before joining), folds to a
    /// name another current member uses: the notice after a join. The
    /// candidate is folded once and compared with the folds kept here.
    pub(crate) fn taken_by_another(&self, candidate: &str, me: Option<MemberId>) -> bool {
        let mine = fold_name(candidate);
        mine[0].is_some()
            && self.members.iter().any(|m| {
                Some(m.id) != me
                    && m.name
                        .as_ref()
                        .is_some_and(|(_, folds)| folds_collide(&mine, &folds.looks))
            })
    }

    /// [`name_refused`] for `candidate`, chosen by `me` (`None` before
    /// joining).
    fn refused(&self, candidate: &str, me: Option<MemberId>) -> bool {
        name_refused(
            &NameFolds::of(candidate),
            me,
            self.members
                .iter()
                .filter_map(|m| m.name.as_ref().map(|(_, folds)| (m.id, folds))),
        )
    }

    fn build(
        ids: Vec<MemberId>,
        records: &CanonicalRecords<'_>,
        secrets: &HashMap<u32, [u8; 32]>,
    ) -> Self {
        let members: Vec<NamedMember> = ids
            .into_iter()
            .map(|id| NamedMember {
                id,
                name: chosen_name(records.get(id), secrets),
            })
            .collect();
        let tags = NameTags::from_folded(
            members.iter().filter_map(|m| {
                let (name, folds) = m.name.as_ref()?;
                Some((
                    m.id,
                    looks_tagged(name),
                    [folds.looks[0].as_ref(), folds.looks[1].as_ref()],
                ))
            }),
            |id: MemberId| member_id_text(id.0 .0),
        );
        RoomNames {
            members,
            tags: Rc::new(tags),
        }
    }
}

/// The current members' ids: the owner, everyone in the members list, and the
/// room's newcomers (provisional members, who post under a name like anyone
/// else). Members kept only as ban evidence are left out, as the @mention
/// pickers leave them out.
fn current_member_ids(state: &ChatRoomStateV1, owner_vk: &VerifyingKey) -> Vec<MemberId> {
    let owner = MemberId::from(owner_vk);
    let newcomers = crate::components::conversation::newcomer_ban::newcomers_of(state, owner_vk);
    std::iter::once(owner)
        .chain(
            state
                .members
                .members
                .iter()
                .map(|m| m.member.id())
                .filter(|id| *id != owner),
        )
        .chain(newcomers.into_iter().map(|n| n.id))
        .collect()
}

/// How many rooms' [`RoomNames`] are kept. One render can touch every room the
/// user is in (the DM rail lists each room with direct messages), plus a
/// viewed room and a notification's room, and the oldest build is dropped
/// first: a bound below the room count would rebuild every room on every
/// render. Far above any real room count; a build is a few hundred bytes per
/// member, and only one build per room state is kept.
const ROOM_NAMES_KEPT: usize = 256;

thread_local! {
    /// Recently built [`RoomNames`], newest last, keyed by what they depend on.
    static ROOM_NAMES: RefCell<Vec<(u64, Rc<RoomNames>)>> = const { RefCell::new(Vec::new()) };
}

/// A room's [`RoomNames`]: built once per room state and shared, so the many
/// surfaces that render names, and every keystroke in a nickname field, reuse
/// one build instead of unsealing and folding every member again.
///
/// The key is a hash of everything the result depends on: the owner, the
/// current member ids in order, each one's canonical record (version and
/// signature, which fixes its content) and the room secrets. Computing it reads
/// each member once and allocates nothing per member, which is the cheap part
/// of a build; unsealing and folding are skipped on a hit.
pub(crate) fn room_names(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Rc<RoomNames> {
    let ids = current_member_ids(state, owner_vk);
    let records = CanonicalRecords::new(&state.member_info);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    owner_vk.as_bytes().hash(&mut hasher);
    for id in &ids {
        id.hash(&mut hasher);
        match records.get(*id) {
            Some(info) => {
                info.member_info.version.hash(&mut hasher);
                info.signature.to_bytes().hash(&mut hasher);
            }
            None => 0xFFu8.hash(&mut hasher),
        }
    }
    let mut versions: Vec<(&u32, &[u8; 32])> = secrets.iter().collect();
    versions.sort_unstable();
    versions.hash(&mut hasher);
    let key = hasher.finish();
    ROOM_NAMES.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(at) = cache.iter().position(|(k, _)| *k == key) {
            let hit = cache.remove(at);
            let names = Rc::clone(&hit.1);
            cache.push(hit);
            return names;
        }
        let names = Rc::new(RoomNames::build(ids, &records, secrets));
        if cache.len() >= ROOM_NAMES_KEPT {
            cache.remove(0);
        }
        cache.push((key, Rc::clone(&names)));
        names
    })
}

/// [`NameTags`] for a room's current members (see [`room_names`]).
pub(crate) fn name_tags_for_room(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Rc<NameTags<MemberId>> {
    room_names(state, owner_vk, secrets).tags()
}

/// The notice for a join going ahead under `name` as `member_id`, if another
/// current member of the room already uses that name (freenet/river#1213).
/// The joining member's own entry never counts, so a re-join under the name
/// they already hold does not warn.
pub(crate) fn join_notice(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
    name: &str,
    member_id: MemberId,
) -> Option<&'static str> {
    room_names(state, owner_vk, secrets)
        .taken_by_another(name, Some(member_id))
        .then_some(NAME_TAKEN_ON_JOIN)
}

/// Mark the rendering component for another render, a moment from now. For a
/// render that read a signal with `try_read` and found it busy: a failed
/// `try_read` does not subscribe, so without this the component could keep its
/// empty fallback until some unrelated signal changed. Does nothing outside a
/// render.
///
/// The render is asked for after [`BUSY_READ_RETRY`], not at once: the guard
/// may be held by an async task across an `await`, and that task can only
/// release it when the event loop gets to run it. Each busy render schedules at
/// most one more, so a guard held for a long time costs one render per
/// [`BUSY_READ_RETRY`], never a render loop. The retry goes with the component
/// if it unmounts first.
pub(crate) fn render_again_after_busy_read() {
    let Some(rt) = dioxus::dioxus_core::Runtime::try_current() else {
        return;
    };
    let Some(scope) = rt.try_current_scope_id() else {
        return;
    };
    dioxus::prelude::spawn(async move {
        crate::util::sleep(BUSY_READ_RETRY).await;
        dioxus::dioxus_core::needs_update_any(scope);
    });
}

/// How long [`render_again_after_busy_read`] waits before the next render.
const BUSY_READ_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

/// Why `typed` cannot be chosen by `me` (`None` before joining), if another
/// current member uses that name ([`name_refused`]). Never for the member's own
/// name.
pub(crate) fn nickname_refusal(
    names: &RoomNames,
    typed: &str,
    me: Option<MemberId>,
) -> Option<&'static str> {
    names.refused(typed, me).then_some(NAME_TAKEN_REFUSAL)
}

/// [`nickname_refusal`] for a join as `member_id` into the room `state`, before
/// anything is signed. A member the room already holds may join again under the
/// name it holds them by.
pub(crate) fn join_refusal(
    state: &ChatRoomStateV1,
    owner_vk: &VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
    name: &str,
    member_id: MemberId,
) -> Option<&'static str> {
    nickname_refusal(&room_names(state, owner_vk, secrets), name, Some(member_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(names: &[(u32, Option<&str>)]) -> NameTags<u32> {
        NameTags::new(names.iter().copied(), |id: u32| {
            member_id_text(i64::from(id) * 0x0101_0101_0101)
        })
    }

    /// The moderator bot's own rule (`comparable` in freenet/river-moderator):
    /// case, spaces, punctuation and its few Cyrillic look-alikes do not make
    /// a different name; a number does.
    #[test]
    fn the_moderator_fold_is_the_bots() {
        let fold = |s: &str| moderator_fold(s).unwrap_or_default();
        for same in [
            "ivanfoster",
            "Ivan  Foster",
            "Ivan-Foster!",
            "IVAN\u{200B}FOSTER",
            "\u{0456}v\u{0430}n f\u{043E}ster",
        ] {
            assert_eq!(fold(same), "ivanfoster", "{same}");
        }
        assert_eq!(fold("Ravon2"), "ravon2");
        assert_eq!(fold("\u{674E}\u{96F7}"), "\u{674E}\u{96F7}");
        assert_eq!(moderator_fold("\u{1F642} -"), None);
    }

    /// What may be chosen, for someone called `current` in a room with one
    /// other member.
    #[test]
    fn a_name_is_refused_only_when_newly_taken() {
        let refused = |candidate: &str, current: Option<&str>, other: &str| {
            let folds: Vec<(u32, NameFolds)> = current
                .map(|c| (1, NameFolds::of(c)))
                .into_iter()
                .chain([(2, NameFolds::of(other))])
                .collect();
            name_refused(
                &NameFolds::of(candidate),
                Some(1),
                folds.iter().map(|(id, f)| (*id, f)),
            )
        };
        assert!(refused("Bob", None, "bob"));
        assert!(refused("Bob", Some("Carl"), "bob"));
        assert!(refused("B0b", Some("Carl"), "Bob"), "looks the same");
        assert!(refused("B.o.b", Some("Carl"), "Bob"), "the bot's match");
        assert!(!refused("Bob 2", Some("Carl"), "Bob"));
        assert!(!refused("BOB", Some("Bob"), "bob"), "shared already");
        assert!(!refused("bob", Some("Bob"), "Carl"), "your own");
        // A look-alike the bot does not match may not become one it does.
        assert!(refused("ian", Some("lan"), "Ian"));
        assert!(
            !refused("\u{1F642}", None, "\u{1F642}"),
            "nothing to compare"
        );
    }

    #[test]
    fn unique_names_get_no_tag() {
        let t = tags(&[(1, Some("Ravon")), (2, Some("Alice")), (3, Some("Bob"))]);
        assert!(t.is_empty());
    }

    #[test]
    fn saved_authors_are_tagged_by_name_and_never_against_their_own_names() {
        let text = |id: u32| format!("{id:08}").chars().rev().collect::<String>();
        let tags = tags_by_name(
            [
                (1, "Ian"),
                (1, "ian"),
                (2, "Ian"),
                (2, "Bob"),
                (3, "Ravon"),
                (3, "ravon"),
            ],
            text,
        );
        assert_eq!(tags[&(1, "Ian")], "1000");
        assert_eq!(tags[&(1, "ian")], "1000");
        assert_eq!(tags[&(2, "Ian")], "2000");
        assert_eq!(tags.len(), 3, "{tags:?}");
    }

    #[test]
    fn an_exact_duplicate_tags_both_members() {
        let t = tags(&[(1, Some("Ravon")), (2, Some("Ravon")), (3, Some("Alice"))]);
        assert_eq!(t.len(), 2);
        assert!(t.get(1).is_some() && t.get(2).is_some(), "symmetric");
        assert_eq!(t.get(3), None);
        assert_ne!(t.get(1), t.get(2));
    }

    #[test]
    fn case_lookalike_accent_and_space_variants_collide() {
        for other in [
            "ravon", "RAVON", "Rav0n", "Rаvon", /* Cyrillic а */
            "Rávon", "Ra von",
        ] {
            let t = tags(&[(1, Some("Ravon")), (2, Some(other))]);
            assert_eq!(t.len(), 2, "{other:?} should collide with Ravon");
        }
    }

    #[test]
    fn distinct_names_do_not_collide() {
        // `Ilan`/`Lian` agree under neither fold (see `confusable::Fold`).
        for (a, b) in [
            ("Ilan", "Lian"),
            ("Amber Worm", "Ember Worm"),
            ("Ann", "Anna"),
        ] {
            assert!(tags(&[(1, Some(a)), (2, Some(b))]).is_empty(), "{a} / {b}");
        }
    }

    #[test]
    fn a_three_way_collision_tags_all_three() {
        let t = tags(&[
            (1, Some("Ravon")),
            (2, Some("ravon")),
            (3, Some("RAV0N")),
            (4, Some("Alice")),
        ]);
        assert_eq!(t.len(), 3);
        assert_eq!(t.get(4), None);
    }

    /// The two folds are joined transitively: `lan` matches `Ian` under the
    /// visual fold and `ian` matches `Ian` under the case fold, so all three are
    /// one group even though `lan` and `ian` agree under neither.
    #[test]
    fn groups_join_across_the_two_folds() {
        assert!(tags(&[(1, Some("lan")), (2, Some("ian"))]).is_empty());
        let t = tags(&[(1, Some("lan")), (2, Some("ian")), (3, Some("Ian"))]);
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn tags_are_lengthened_for_a_group_sharing_a_prefix() {
        let texts = |id: u32| match id {
            1 => "ABCDEFGH".to_owned(),
            2 => "ABCDXFGH".to_owned(),
            3 => "QRSTUVWX".to_owned(),
            _ => "ZZZZZZZZ".to_owned(),
        };
        let t = NameTags::new(
            [(1, Some("Ravon")), (2, Some("Ravon")), (3, Some("Ravon"))],
            texts,
        );
        assert_eq!(t.get(1), Some("ABCDE"));
        assert_eq!(t.get(2), Some("ABCDX"));
        assert_eq!(t.get(3), Some("QRSTU"), "the whole group shares one length");
        // A different group keeps the short form.
        let t = NameTags::new([(3, Some("Bob")), (4, Some("bob"))], texts);
        assert_eq!(t.get(3), Some("QRST"));
        assert_eq!(t.get(4), Some("ZZZZ"));
    }

    #[test]
    fn identical_id_texts_stop_at_their_full_length() {
        let t = NameTags::new([(1, Some("A b")), (2, Some("Ab"))], |_| "ABCDEF".to_owned());
        assert_eq!(t.get(1), Some("ABCDEF"));
    }

    #[test]
    fn the_tag_disappears_when_the_collision_ends() {
        let before = tags(&[(1, Some("Ravon")), (2, Some("Ravon"))]);
        assert_eq!(before.len(), 2);
        // Member 2 renamed.
        assert!(tags(&[(1, Some("Ravon")), (2, Some("Raven"))]).is_empty());
        // Member 2 left.
        assert!(tags(&[(1, Some("Ravon"))]).is_empty());
    }

    #[test]
    fn placeholders_never_collide_but_generated_handles_do() {
        assert!(tags(&[(1, None), (2, None), (3, Some("Ravon"))]).is_empty());
        let t = tags(&[(1, Some("Amber Worm")), (2, Some("Amber Worm"))]);
        assert_eq!(t.len(), 2);
        // A typed name equal to a placeholder's text only collides with another typed one.
        assert!(tags(&[(1, Some("Unknown")), (2, None)]).is_empty());
        assert_eq!(tags(&[(1, Some("Unknown")), (2, Some("unknown"))]).len(), 2);
    }

    #[test]
    fn a_member_listed_twice_does_not_collide_with_themselves() {
        assert!(tags(&[(1, Some("Ravon")), (1, Some("Ravon"))]).is_empty());
    }

    #[test]
    fn names_that_fold_to_nothing_never_collide() {
        assert!(tags(&[(1, Some("  ")), (2, Some("\u{200B}"))]).is_empty());
    }

    #[test]
    fn the_tag_is_deterministic_whatever_the_order() {
        let a = tags(&[(1, Some("Ravon")), (2, Some("ravon")), (3, Some("x"))]);
        let b = tags(&[(3, Some("x")), (2, Some("ravon")), (1, Some("Ravon"))]);
        assert_eq!(a, b);
    }

    #[test]
    fn tagged_appends_the_tag() {
        assert_eq!(tagged("Ravon", Some("6TYP")), "Ravon · 6TYP");
        assert_eq!(tagged("Ravon", None), "Ravon");
    }

    #[test]
    fn the_warning_ignores_the_members_own_name_and_placeholders() {
        let room = [(1u32, Some("Ravon")), (2, Some("Alice")), (3, None)];
        assert!(name_taken_by_another("ravon", Some(2), room));
        assert!(name_taken_by_another("Rav0n", None, room));
        assert!(!name_taken_by_another("Ravon", Some(1), room), "own name");
        assert!(!name_taken_by_another("Bob", Some(2), room));
        assert!(
            !name_taken_by_another("Unknown", Some(2), room),
            "placeholder"
        );
        assert!(!name_taken_by_another("", Some(2), room), "empty");
    }

    #[test]
    fn member_id_text_starts_with_the_shown_member_id() {
        use river_core::room_state::member::MemberId;
        for n in [0i64, 1, -1, 42, i64::MAX, i64::MIN, 0x1234_5678_9abc_def0] {
            let id = MemberId(freenet_scaffold::util::FastHash(n));
            let full = member_id_text(n);
            assert_eq!(full.len(), 13);
            assert!(full.starts_with(&id.to_string()), "{full} vs {id}");
        }
    }

    thread_local! {
        static FOLD_EQ_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// A fold result that counts how often two are compared.
    // Its `eq` only adds the count, so equal values still hash the same.
    #[allow(clippy::derived_hash_with_manual_eq)]
    #[derive(Hash)]
    struct Counted(String);
    impl PartialEq for Counted {
        fn eq(&self, other: &Self) -> bool {
            FOLD_EQ_CALLS.with(|c| c.set(c.get() + 1));
            self.0 == other.0
        }
    }
    impl Eq for Counted {}

    /// Tags for `names` with every fold, fold comparison and `id_text` call
    /// counted: (tags, folds, comparisons, id_text calls).
    fn counted(names: &[(u32, Option<&str>)]) -> (NameTags<u32>, usize, usize, usize) {
        let folds = std::cell::Cell::new(0);
        let ids = std::cell::Cell::new(0);
        FOLD_EQ_CALLS.with(|c| c.set(0));
        let t = NameTags::from_folded(
            names.iter().filter_map(|&(id, name)| {
                let name = name?;
                folds.set(folds.get() + 1);
                Some((
                    id,
                    looks_tagged(name),
                    fold_name(name).map(|f| f.map(Counted)),
                ))
            }),
            |id: u32| {
                ids.set(ids.get() + 1);
                member_id_text(i64::from(id) << 24)
            },
        );
        (t, folds.get(), FOLD_EQ_CALLS.with(|c| c.get()), ids.get())
    }

    /// 2000 members, the size the issue names, in the common case (all distinct)
    /// and the worst (all sharing one name). Counted, not timed: each name is
    /// folded once, folds are compared only when their hashes look alike (once
    /// per fold for a member joining a group), and only tagged members' IDs are
    /// read. A pairwise comparison would make about 2,000,000 comparisons here.
    #[test]
    fn large_rooms_are_linear() {
        const N: usize = 2000;
        let names: Vec<String> = (0..N).map(|i| format!("Member {i}")).collect();
        let distinct: Vec<(u32, Option<&str>)> = names
            .iter()
            .enumerate()
            .map(|(i, n)| (i as u32, Some(n.as_str())))
            .collect();
        let (t, folds, compares, ids) = counted(&distinct);
        assert!(t.is_empty());
        assert_eq!(folds, N, "one fold per member");
        // The hash table compares two keys whose hashes share their top bits,
        // a few hundred times here; a pairwise check would make 2,000,000.
        assert!(compares <= N, "{compares} comparisons for distinct names");
        assert_eq!(ids, 0, "no ID read for an untagged member");

        let same: Vec<(u32, Option<&str>)> = (0..N as u32).map(|i| (i, Some("Ravon"))).collect();
        let (t, folds, compares, ids) = counted(&same);
        assert_eq!(t.len(), N);
        assert_eq!(folds, N);
        assert!(
            compares <= 3 * N,
            "{compares} comparisons for one shared name"
        );
        assert_eq!(ids, N);
        let tags: HashSet<&str> = (0..N as u32).filter_map(|i| t.get(i)).collect();
        assert_eq!(tags.len(), N, "every tag in one group is distinct");
        for i in 0..N as u32 {
            let tag = t.get(i).unwrap();
            assert!(member_id_text(i64::from(i) << 24).starts_with(tag));
            assert!((MIN_TAG_LEN..=13).contains(&tag.len()), "{tag}");
        }
    }

    #[test]
    fn member_id_text_known_vectors() {
        assert_eq!(member_id_text(0), "AAAAAAAAAAAAA");
        assert_eq!(member_id_text(-1), "7777777777776");
        assert_eq!(member_id_text(1), "AEAAAAAAAAAAA");
    }

    /// A nickname that already looks tagged (`Ravon · Q7AB`) does not fold onto
    /// `Ravon`, so it would otherwise render exactly like a real tagged Ravon on
    /// every plain-text surface. It is always tagged, alone or not.
    #[test]
    fn a_name_that_looks_tagged_is_always_tagged() {
        let t = tags(&[
            (1, Some("Ravon")),
            (2, Some("Ravon")),
            (3, Some("Ravon · Q7AB")),
            (4, Some("Alice")),
        ]);
        assert!(
            t.get(3).is_some(),
            "the forged tag gets a real one after it"
        );
        assert!(t.get(1).is_some() && t.get(2).is_some());
        assert_eq!(t.get(4), None);
        let alone = |name: &str| tags(&[(1, Some(name))]).get(1).is_some();
        // Written out here rather than taken from the rule, so a narrower rule fails.
        for separator in [
            " \u{00B7} ", // MIDDLE DOT, the real separator
            " \u{2022} ", // BULLET
            " \u{2024} ", // ONE DOT LEADER
            " \u{2E33} ", // RAISED DOT
            " \u{25CF} ", // BLACK CIRCLE
            " \u{2218} ", // RING OPERATOR
            " \u{0660} ", // ARABIC-INDIC DIGIT ZERO, a digit that renders as a dot
            "\u{0660}",
            " \u{06F0} ", // EXTENDED ARABIC-INDIC DIGIT ZERO
            "_",          // a gamer-style handle, `name_2024`, is tagged too
            "\u{FF0E}",   // FULLWIDTH FULL STOP
            " | ",
            " : ",
            " / ",
            "-",
            "\u{00B7}",
        ] {
            assert!(alone(&format!("Ravon{separator}Q7AB")), "{separator:?}");
        }
        assert!(alone("Ravon · Q7\u{0410}\u{0412}"), "Cyrillic capitals");
        assert!(alone("Ravon · 6TYPQ7ABCDEFG"), "a whole 13-character ID");
        assert!(alone("· Q7AB"), "a tag alone");
        // What draws nothing does not hide the tag: a joiner (kept by the
        // sanitiser after a non-ASCII letter), a combining mark, a space.
        assert!(alone("Ravon · Q7\u{0410}\u{0412}\u{200D}"), "trailing ZWJ");
        assert!(alone("Ravon · Q7\u{0410}\u{0412}\u{200C}"), "trailing ZWNJ");
        assert!(alone("Ravon · Q7AB\u{0301}"), "trailing combining mark");
        assert!(alone("Ravon · Q7AB "), "trailing space");
        for innocent in [
            "Ravon Q7AB",             // a space alone is not a separator
            "Bob 2024",               //
            "Ravon · Q7A",            // too short to be a tag
            "Ravon · 6TYPQ7ABCDEFGH", // longer than any ID
            "Ravon · q7ab",           // tags are capitals
            "Q7AB",                   // nothing before it
            "Col\u{00B7}lectiu",      // a dot inside a word
            "\u{30B8}\u{30E7}\u{30F3}\u{30FB}\u{30B9}\u{30DF}\u{30B9}", // ジョン・スミス
            "Ravon · Q7AB!",          // ends in something else
            // Scripts without case: a letter is not a separator.
            "\u{674E}\u{96F7} 2024",                 // 李雷 2024
            "\u{674E}\u{96F7}2024",                  // 李雷2024
            "\u{0645}\u{062D}\u{0645}\u{062F} 2024", // محمد 2024
            "\u{5C0F}\u{660E}ABCD",                  // 小明ABCD
        ] {
            assert!(!alone(innocent), "{innocent:?}");
        }
    }

    /// The tooltip says why a tag is there: a name that ends like a tag, or
    /// another member whose name looks the same.
    #[test]
    fn the_tooltip_says_why_the_tag_is_shown() {
        assert_eq!(tag_tooltip("Ravon · Q7AB"), LOOKS_TAGGED_TOOLTIP);
        assert_eq!(tag_tooltip("Ravon"), NAME_TAG_TOOLTIP);
        assert_ne!(LOOKS_TAGGED_TOOLTIP, NAME_TAG_TOOLTIP);
        assert_eq!(
            tag_reason("Ravon · Q7AB"),
            "because this name ends in something that looks like an ID."
        );
        assert_eq!(
            tag_reason("Ravon"),
            "because another member's name looks the same."
        );
    }

    /// The web glue against a real room state: who counts as a current member
    /// and which names are placeholders is decided from the state.
    mod pipeline {
        use super::super::*;
        use ed25519_dalek::{Signer, SigningKey};
        use river_core::room_state::member::{AuthorizedMember, Member};
        use river_core::room_state::member_info::MemberInfo;
        use river_core::room_state::provisional::{
            AdmissionEvidence, AuthorizedProvisionalMember, ProvisionalMember,
        };

        const SECRET: [u8; 32] = [9; 32];

        fn key(n: u8) -> SigningKey {
            SigningKey::from_bytes(&[n; 32])
        }

        fn id(n: u8) -> MemberId {
            MemberId::from(&key(n).verifying_key())
        }

        /// Owner 1 is "Ravon". Members: 2 "ravon", 3 "Ravon" sealed under the
        /// room secret, 4 typed "Unknown", 5 with no record, 6 a name of
        /// spaces, 7 "Alice", 11 "Ravon · Q7AB" (a name that ends like a tag).
        /// 8 "Ravon" is held only as ban evidence. Newcomer 10 is "RAVON".
        fn state() -> (ChatRoomStateV1, VerifyingKey) {
            let owner = key(1);
            let owner_id = id(1);
            let mut state = ChatRoomStateV1::default();
            state.configuration.configuration.owner_member_id = owner_id;
            let record = |n: u8| {
                AuthorizedMember::new(
                    Member {
                        owner_member_id: owner_id,
                        invited_by: owner_id,
                        member_vk: key(n).verifying_key(),
                    },
                    &owner,
                )
            };
            for n in [2, 3, 4, 5, 6, 7, 11] {
                state.members.members.push(record(n));
            }
            state.ban_evidence.members.push(record(8));
            state.provisional.entries.push(AuthorizedProvisionalMember {
                provisional: ProvisionalMember {
                    member_vk: key(10).verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                signature: key(10).sign(b"test"),
            });
            for (n, text) in [
                (1, "Ravon"),
                (2, "ravon"),
                (4, "Unknown"),
                (6, "   "),
                (7, "Alice"),
                (8, "Ravon"),
                (10, "RAVON"),
                (11, "Ravon \u{00B7} Q7AB"),
            ] {
                name(&mut state, n, text);
            }
            let mut sealed = MemberInfo::new_public(id(3), 1, String::new());
            sealed.preferred_nickname = river_core::ecies::seal_bytes(b"Ravon", &SECRET, 1);
            state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(sealed, &key(3)));
            (state, owner.verifying_key())
        }

        fn name(state: &mut ChatRoomStateV1, n: u8, text: &str) {
            state
                .member_info
                .member_info
                .retain(|i| i.member_info.member_id != id(n));
            state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(
                    MemberInfo::new_public(id(n), 2, text.into()),
                    &key(n),
                ));
        }

        fn tagged_ids(tags: &NameTags<MemberId>) -> Vec<u8> {
            (1..=11).filter(|&n| tags.get(id(n)).is_some()).collect()
        }

        #[test]
        fn current_members_and_chosen_names_come_from_the_state() {
            let (state, owner) = state();
            let names = room_names(&state, &owner, &HashMap::new());
            assert_eq!(
                names.names().map(|(m, _)| m).collect::<Vec<_>>(),
                [1, 2, 3, 4, 5, 6, 7, 11, 10].map(id),
                "owner, members, newcomers; not ban evidence"
            );
            let name_of = |n: u8| names.names().find(|(m, _)| *m == id(n)).unwrap().1;
            assert_eq!(name_of(3), None, "undecryptable without the secret");
            assert_eq!(name_of(4), Some("Unknown"), "a typed Unknown is a name");
            assert_eq!(name_of(5), None, "no record");
            assert_eq!(name_of(6), None, "folds to nothing");
            assert_eq!(names.len(), 9);
            // The owner, a member and a newcomer collide; the sealed Ravon cannot
            // be read, and the ban-evidence Ravon is not in the room. Member 11's
            // name collides with nobody's but ends like a tag, so it is tagged
            // alone.
            assert_eq!(tagged_ids(&names.tags()), [1, 2, 10, 11]);

            let secrets = HashMap::from([(1u32, SECRET)]);
            let tags = name_tags_for_room(&state, &owner, &secrets);
            assert_eq!(
                tagged_ids(&tags),
                [1, 2, 3, 10, 11],
                "readable with the secret"
            );
        }

        #[test]
        fn a_typed_unknown_collides_only_with_another_typed_one() {
            let (mut state, owner) = state();
            assert!(
                tagged_ids(&name_tags_for_room(&state, &owner, &HashMap::new()))
                    .iter()
                    .all(|n| ![4, 5].contains(n))
            );
            name(&mut state, 7, "unknown");
            let tags = name_tags_for_room(&state, &owner, &HashMap::new());
            assert!(tags.get(id(4)).is_some() && tags.get(id(7)).is_some());
            assert_eq!(tags.get(id(5)), None, "the placeholder never collides");
        }

        /// One build per state, shared; a rename makes a new one, and the
        /// tags follow it.
        #[test]
        fn a_build_is_shared_until_the_state_changes() {
            let (mut state, owner) = state();
            let a = room_names(&state, &owner, &HashMap::new());
            let b = room_names(&state, &owner, &HashMap::new());
            assert!(Rc::ptr_eq(&a, &b), "the second call reuses the first build");
            name(&mut state, 2, "Bob");
            name(&mut state, 10, "Carol");
            let c = room_names(&state, &owner, &HashMap::new());
            assert!(!Rc::ptr_eq(&a, &c));
            assert_eq!(
                tagged_ids(&c.tags()),
                [11],
                "the collision ended with the renames"
            );
            let with_secret = room_names(&state, &owner, &HashMap::from([(1u32, SECRET)]));
            assert!(
                !Rc::ptr_eq(&c, &with_secret),
                "the secrets are part of the key"
            );
            assert_eq!(tagged_ids(&with_secret.tags()), [1, 3, 11]);
            let other_secret = room_names(&state, &owner, &HashMap::from([(1u32, [7; 32])]));
            assert!(
                !Rc::ptr_eq(&with_secret, &other_secret),
                "a secret's value is part of the key, not only its version"
            );
        }

        /// Every change to who is current makes a new build: a newcomer with
        /// no record arriving, a member leaving, and one placeholder member
        /// swapped for another, which only the member ids tell apart.
        #[test]
        fn a_build_follows_who_is_current() {
            let (mut state, owner) = state();
            let none = HashMap::new();
            let before = room_names(&state, &owner, &none);

            state.provisional.entries.push(AuthorizedProvisionalMember {
                provisional: ProvisionalMember {
                    member_vk: key(12).verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce: 0 },
                },
                signature: key(12).sign(b"test"),
            });
            let arrived = room_names(&state, &owner, &none);
            assert!(!Rc::ptr_eq(&before, &arrived), "a newcomer arrived");
            assert_eq!(arrived.len(), before.len() + 1);
            state.provisional.entries.pop();

            let at = |state: &ChatRoomStateV1, n: u8| {
                state
                    .members
                    .members
                    .iter()
                    .position(|m| m.member.id() == id(n))
                    .unwrap()
            };
            let mut left = state.clone();
            left.members.members.remove(at(&left, 2));
            let left = room_names(&left, &owner, &none);
            assert!(!Rc::ptr_eq(&before, &left), "a member left");
            assert_eq!(left.tags().get(id(2)), None);

            // Member 5 has no record; 12, also without one, takes their place.
            let mut swapped = state.clone();
            let five = at(&swapped, 5);
            swapped.members.members[five].member.member_vk = key(12).verifying_key();
            let swapped = room_names(&swapped, &owner, &none);
            assert!(!Rc::ptr_eq(&before, &swapped), "a placeholder was swapped");
            assert!(swapped
                .names()
                .any(|(m, name)| m == id(12) && name.is_none()));
            assert!(!swapped.names().any(|(m, _)| m == id(5)));
        }

        /// The DM rail reads every room with direct messages in one render, so
        /// the cache keeps more rooms than a user has: a second pass over many
        /// rooms rebuilds none of them.
        #[test]
        fn many_rooms_are_each_built_once() {
            let (state, _) = state();
            let none = HashMap::new();
            let owners: Vec<VerifyingKey> = (20..60).map(|n| key(n).verifying_key()).collect();
            let first: Vec<Rc<RoomNames>> = owners
                .iter()
                .map(|o| room_names(&state, o, &none))
                .collect();
            for (o, built) in owners.iter().zip(&first) {
                assert!(Rc::ptr_eq(built, &room_names(&state, o, &none)));
            }
        }

        /// Joining under a name in use is refused, by how it looks and by the
        /// moderator bot's rule; a free name, a name whose holder left and the
        /// name the room holds the joiner by are not.
        #[test]
        fn a_join_under_a_name_in_use_is_refused() {
            let (mut state, owner) = state();
            name(&mut state, 5, "scottd");
            let none = HashMap::new();
            let refused = |state: &ChatRoomStateV1, name: &str, me: u8| {
                join_refusal(state, &owner, &none, name, id(me)).is_some()
            };
            for taken in ["scottd", "ScottD", " Scott D ", "scott_d", "Scott-D."] {
                assert!(refused(&state, taken, 20), "{taken}");
                assert!(!refused(&state, taken, 5), "{taken}: the holder, again");
            }
            assert!(refused(&state, "RAVON", 20), "the owner's");
            assert!(!refused(&state, "scottd2", 20));
            assert!(!refused(&state, "Zed", 20));
            assert!(!refused(&state, "ravon", 2), "already shared: may be kept");
            assert!(refused(&state, "scottd", 2), "not a name they share");

            state.members.members.retain(|m| m.member.id() != id(5));
            assert!(!refused(&state, "scottd", 20), "its holder left");
        }

        /// A private room's names count once its secret is held.
        #[test]
        fn a_join_reads_sealed_names_with_the_secrets_held() {
            let (mut state, owner) = state();
            let mut sealed = MemberInfo::new_public(id(5), 1, String::new());
            sealed.preferred_nickname = river_core::ecies::seal_bytes(b"scottd", &SECRET, 1);
            state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(sealed, &key(5)));
            let held = HashMap::from([(1, SECRET)]);
            assert!(join_refusal(&state, &owner, &held, "ScottD", id(20)).is_some());
            assert!(join_refusal(&state, &owner, &HashMap::new(), "ScottD", id(20)).is_none());
        }

        /// The nickname field's refusal: for a name another member uses, never
        /// for the member's own, never for a placeholder.
        #[test]
        fn the_nickname_refusal_ignores_your_own_name_and_placeholders() {
            let (state, owner) = state();
            let names = room_names(&state, &owner, &HashMap::new());
            assert_eq!(
                nickname_refusal(&names, "\u{0410}lice", Some(id(2))),
                Some(NAME_TAKEN_REFUSAL),
                "a look-alike (Cyrillic A) of another member's name"
            );
            assert_eq!(
                nickname_refusal(&names, "Alice", Some(id(7))),
                None,
                "your own name"
            );
            assert_eq!(
                nickname_refusal(&names, "Alice", None),
                Some(NAME_TAKEN_REFUSAL),
                "before joining, every member counts"
            );
            assert_eq!(nickname_refusal(&names, "Unknown", Some(id(4))), None);
            assert_eq!(nickname_refusal(&names, "   ", Some(id(4))), None, "empty");
            assert_eq!(nickname_refusal(&names, "Zed", Some(id(4))), None);
            // A name that ends like a tag is only tagged: it is not taken by,
            // and does not take, the name it starts with.
            assert_eq!(
                nickname_refusal(&names, "Ravon \u{00B7} Q7AB", Some(id(11))),
                None
            );
            assert_eq!(
                nickname_refusal(&names, "Ravon \u{00B7} Q7AB", Some(id(4))),
                Some(NAME_TAKEN_REFUSAL)
            );
            assert_eq!(
                nickname_refusal(&names, "Ravon", Some(id(11))),
                Some(NAME_TAKEN_REFUSAL),
                "others use Ravon"
            );
        }

        /// The toast after an invitation join: the joiner's own entry never
        /// counts, so re-joining under the name you hold says nothing.
        #[test]
        fn the_join_notice_ignores_the_joiners_own_entry() {
            let (state, owner) = state();
            let secrets = HashMap::new();
            assert_eq!(
                join_notice(&state, &owner, &secrets, "ALICE", id(9)),
                Some(NAME_TAKEN_ON_JOIN)
            );
            assert_eq!(join_notice(&state, &owner, &secrets, "Alice", id(7)), None);
            assert_eq!(join_notice(&state, &owner, &secrets, "Zed", id(9)), None);
            assert_eq!(
                join_notice(&state, &owner, &secrets, "Ravon \u{00B7} Q7AB", id(11)),
                None
            );
            // Member 4's own typed Unknown does not count against them.
            assert_eq!(
                join_notice(&state, &owner, &secrets, "Unknown", id(4)),
                None
            );
        }

        /// `CanonicalRecords` agrees with `MemberInfoV1::canonical` when a member
        /// holds several records, as before `dedup_to_canonical` runs.
        #[test]
        fn several_records_for_one_member_resolve_as_canonical_does() {
            let (mut state, owner) = state();
            state
                .member_info
                .member_info
                .push(AuthorizedMemberInfo::new_with_member_key(
                    MemberInfo::new_public(id(7), 5, "Ravon".into()),
                    &key(7),
                ));
            let records = CanonicalRecords::new(&state.member_info);
            for n in 1..=11 {
                assert_eq!(
                    records.get(id(n)).map(|r| r.signature),
                    state.member_info.canonical(id(n)).map(|r| r.signature),
                    "member {n}"
                );
            }
            let tags = name_tags_for_room(&state, &owner, &HashMap::new());
            assert!(tags.get(id(7)).is_some(), "the newer record's name counts");
        }
    }

    /// A source file's production code with whitespace removed: full-line
    /// comments and every `#[cfg(test)]` item are dropped first, so a needle
    /// cannot be satisfied by a comment or a test that spells it out, and
    /// formatting cannot break one.
    fn production_code(src: &str) -> String {
        let code: String = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = String::new();
        let mut rest = code.as_str();
        while let Some(at) = rest.find("#[cfg(test)]") {
            out.push_str(&rest[..at]);
            rest = &rest[at + "#[cfg(test)]".len()..];
            // Skip the item: to its `;` or past its balanced braces.
            let open = rest.find('{');
            let semi = rest.find(';');
            match (open, semi) {
                (Some(o), Some(sc)) if sc < o => rest = &rest[sc + 1..],
                (Some(o), _) => {
                    // Braces inside string and char literals (`"map(|e|{"`,
                    // `'}'`, `r#"{"#`) are not counted, or the item would end
                    // in the wrong place. Delimiters are ASCII, so bytes do.
                    let b = &rest.as_bytes()[o..];
                    let (mut i, mut depth, mut end) = (0, 0usize, rest.len());
                    while i < b.len() {
                        match b[i] {
                            b'"' => {
                                i += 1;
                                while i < b.len() && b[i] != b'"' {
                                    i += if b[i] == b'\\' { 2 } else { 1 };
                                }
                            }
                            b'r' if b.get(i + 1) == Some(&b'#') => {
                                let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                                if b.get(i + 1 + hashes) == Some(&b'"') {
                                    let close = format!("\"{}", "#".repeat(hashes));
                                    let from = i + 2 + hashes;
                                    i = rest[o + from..]
                                        .find(&close)
                                        .map_or(b.len(), |at| from + at + close.len() - 1);
                                }
                            }
                            b'\'' if b.get(i + 1) == Some(&b'\\') => {
                                i += 2;
                                while i < b.len() && b[i] != b'\'' {
                                    i += 1;
                                }
                            }
                            b'\'' if b.get(i + 2) == Some(&b'\'') => i += 2,
                            b'{' => depth += 1,
                            b'}' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = o + i + 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    rest = &rest[end..];
                }
                (None, Some(sc)) => rest = &rest[sc + 1..],
                (None, None) => rest = "",
            }
        }
        out.push_str(rest);
        out.split_whitespace().collect()
    }

    fn count(code: &str, needle: &str) -> usize {
        let needle: String = needle.split_whitespace().collect();
        code.matches(&needle).count()
    }

    /// `production_code` drops what it must and keeps what it must.
    #[test]
    fn production_code_drops_comments_and_test_items() {
        let src = "fn a() { tagged(x) }\n// tagged(y)\n#[cfg(test)]\nmod tests { fn t() { tagged(z) { } } }\n#[cfg(test)]\nuse q::tagged;\nfn b() {}";
        assert_eq!(production_code(src), "fna(){tagged(x)}fnb(){}");
        // A brace in a test's string or char literal does not end the item early
        // or late, so code after it is still read.
        let src = "#[cfg(test)]\nmod tests { fn t() { f(\"map(|e|{\"); g('}', '\"', '\\''); h(\"\\\"\"); k(r#\"}\"{\"#); } }\nfn c() { tagged(w) }";
        assert_eq!(production_code(src), "fnc(){tagged(w)}");
    }

    /// The source files the surfaces below live in, by short name.
    fn sources() -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "conversation.rs",
                include_str!("../components/conversation.rs"),
            ),
            (
                "conversation/message_input.rs",
                include_str!("../components/conversation/message_input.rs"),
            ),
            (
                "conversation/mention.rs",
                include_str!("../components/conversation/mention.rs"),
            ),
            ("members.rs", include_str!("../components/members.rs")),
            (
                "members/member_info_modal.rs",
                include_str!("../components/members/member_info_modal.rs"),
            ),
            (
                "members/member_info_modal/nickname_field.rs",
                include_str!("../components/members/member_info_modal/nickname_field.rs"),
            ),
            (
                "direct_messages/dm_thread_modal.rs",
                include_str!("../components/direct_messages/dm_thread_modal.rs"),
            ),
            (
                "direct_messages/invite_via_dm_picker_modal.rs",
                include_str!("../components/direct_messages/invite_via_dm_picker_modal.rs"),
            ),
            (
                "room_list/dm_rail_section.rs",
                include_str!("../components/room_list/dm_rail_section.rs"),
            ),
            (
                "app/notifications.rs",
                include_str!("../components/app/notifications.rs"),
            ),
            (
                "viewed_room.rs",
                include_str!("../components/viewed_room.rs"),
            ),
            (
                "get_response.rs",
                include_str!("../components/app/freenet_api/response_handler/get_response.rs"),
            ),
        ]
    }

    /// Every web surface that names a member is wired to the tag, and both
    /// prompts that pick a name are wired to the name-in-use notice
    /// (freenet/river#1213). Behaviour is tested where a surface has a pure
    /// seam (`colliding_author_names_carry_member_id_tags`,
    /// `newcomers_with_colliding_names_carry_member_id_tags`, the pipeline
    /// tests above); this pins the render sites that have none. Each needle is
    /// the line that puts the tag or the notice on screen, counted in
    /// production code only, so deleting one of two sites fails here too.
    #[test]
    fn the_tag_is_wired_into_every_name_surface() {
        let wiring: &[(&str, &[(&str, usize)])] = &[
            (
                "conversation.rs",
                &[
                    // author line
                    ("member_id_tag(\"message-author-id-tag\",&group.author_name,tag)", 1),
                    // mention chips and reply quotes are rendered from the tagged names
                    ("tagged_names=member_names.iter().map(|(id,name)|(*id,tagged(name,name_tags.get(*id))))", 1),
                    ("tag_reply_author(&mutreply_strip,messages_state,name_tags);", 1),
                    // join/leave event summaries
                    ("names:vec![tagged(&author_name,name_tags.get(author_id))]", 1),
                    (".push(tagged(&author_name,name_tags.get(author_id)));", 1),
                    // reactor list
                    ("tagged(&name,name_tags.get(*reactor_id))", 1),
                    // the reply banner gets the group's tag
                    ("author_tag:group.author_tag.clone(),", 1),
                    ("author_tag:reply_author_tag.clone(),", 1),
                    // mention autocomplete, composer and edit form
                    ("name_tags:composer_name_tags,", 1),
                    ("name_tags:name_tags.clone(),", 1),
                    // newcomer ban (mobile sheet and footer), the sponsor marker and the aria labels,
                    // and the author line of a copy across messages
                    ("tagged(&group.author_name,group.author_tag.as_deref())", 4),
                    ("ban_newcomer_label(&shown_author)", 1),
                    ("message_action_label(\"Reply\",\"to\",&shown_author,", 1),
                ],
            ),
            (
                "conversation/message_input.rs",
                &[("ctx.author_tag.as_deref()", 2), ("name_tags:name_tags.clone()", 1)],
            ),
            (
                "conversation/mention.rs",
                &[("member_id_tag(\"mention-option-id-tag\",&name,tag)", 1)],
            ),
            (
                "members.rs",
                &[
                    ("member_id_tag(\"member-list-id-tag\"", 1),
                    // the tag's tooltip says why it is shown
                    ("letwhy=crate::util::name_collision::tag_tooltip(name);", 1),
                    ("title:why,", 1),
                    ("member_id_tag(\"newcomer-id-tag\"", 1),
                    ("Appointer::Member(name,id)=>{crate::util::name_collision::tagged(name,name_tags.get(*id))}", 1),
                    ("tagged(&row.name,row.id_tag.as_deref())", 3),
                ],
            ),
            (
                "members/member_info_modal.rs",
                &[
                    ("badge.appointer_names(&name_tags)", 1),
                    ("tagged(&nickname,name_tags.get(inviter_id))", 1),
                    ("nickname:target_shown.clone(),", 2),
                ],
            ),
            (
                "members/member_info_modal/nickname_field.rs",
                &[
                    ("\"data-testid\":\"nickname-taken-error\"", 1),
                    ("\"data-testid\":\"member-info-id-tag\"", 1),
                    ("tag_reason(&initial_nickname_for_revert)", 1),
                    ("nickname_refusal(&names,typed,Some(member_id))", 1),
                    ("nickname_refusal(&names,&new_value,Some(member_id),)", 1),
                ],
            ),
            (
                "direct_messages/dm_thread_modal.rs",
                &[
                    ("member_id_tag(\"dm-thread-peer-id-tag\"", 1),
                    ("member_id_tag(\"dm-author-id-tag\"", 1),
                ],
            ),
            (
                "direct_messages/invite_via_dm_picker_modal.rs",
                &[("tags.get(target_peer)", 1)],
            ),
            (
                "room_list/dm_rail_section.rs",
                &[
                    ("member_id_tag(\"dm-rail-peer-id-tag\"", 1),
                    ("member_id_tag(\"dm-archived-peer-id-tag\"", 1),
                    ("peer_tag:name_tags.get(peer).map(str::to_owned),", 1),
                    ("letpeer_tag=meta.and_then(|m|m.tags.get(*peer))", 1),
                    ("tagged(&entry.peer_nickname,entry.peer_tag.as_deref())", 1),
                ],
            ),
            (
                "app/notifications.rs",
                &[("letsender_name=crate::util::name_collision::tagged(&sender_name,sender_tag.as_deref());", 1)],
            ),
            (
                "viewed_room.rs",
                &[
                    ("member_id_tag(\"viewed-room-author-id-tag\"", 1),
                    ("member_id_tag(\"viewed-room-member-id-tag\"", 1),
                    ("\"data-testid\":\"viewed-room-nickname-taken-error\"", 1),
                    ("taken:names_in_use(&owner_vk)", 1),
                    ("nickname_refusal(names,&nickname.read(),*me)", 1),
                ],
            ),
            (
                "get_response.rs",
                &[
                    ("receive_invitation_modal::join_nickname_refusal(", 1),
                    ("crate::util::name_collision::join_notice(", 1),
                    ("show_toast(notice,None)", 1),
                ],
            ),
        ];
        let sources = sources();
        for (file, needles) in wiring {
            let src = sources.iter().find(|(f, _)| f == file).expect(file).1;
            let code = production_code(src);
            for (needle, want) in *needles {
                assert_eq!(
                    count(&code, needle),
                    *want,
                    "{file}: the name-collision wiring `{needle}`"
                );
            }
        }
    }

    /// The places that read a member's bare nickname, per file, across every
    /// component file. A new one, in a listed file or a new one, fails here, so
    /// whoever adds it decides whether it renders a name and needs the tag
    /// (#1213). Avatar initials, sorting, search and the tag-free inputs to
    /// tagging are the expected bare reads.
    #[test]
    fn bare_nickname_reads_are_accounted_for() {
        let allowed: HashMap<&str, usize> = HashMap::from([
            ("conversation.rs", 3),
            ("members.rs", 4),
            ("members/member_info_modal.rs", 2),
            ("members/member_info_modal/nickname_field.rs", 1),
            ("direct_messages/dm_thread_modal.rs", 1),
            ("direct_messages/invite_via_dm_picker_modal.rs", 1),
            ("room_list/dm_rail_section.rs", 2),
            ("app/notifications.rs", 1),
            ("viewed_room.rs", 2),
            // The user's own two names in the older-identity question.
            ("app/freenet_api/archived_recovery.rs", 1),
        ]);
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/components");
        let mut dirs = vec![root.clone()];
        let mut seen = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let file = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let code = production_code(&std::fs::read_to_string(&path).unwrap());
                let reads = count(&code, "display_nickname(") - count(&code, "fndisplay_nickname(");
                assert_eq!(
                    reads,
                    allowed.get(file.as_str()).copied().unwrap_or(0),
                    "{file}: bare nickname reads changed; does the new one render a name?"
                );
                seen += usize::from(allowed.contains_key(file.as_str()));
            }
        }
        assert_eq!(seen, allowed.len(), "every listed file was read");
    }
}
