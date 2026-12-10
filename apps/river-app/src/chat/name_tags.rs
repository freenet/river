//! A short member-ID tag next to names that two or more current members share
//! (freenet/river#1213): `Ravon · 6TYP`. The rules are the web UI's
//! (`ui/src/util/name_collision.rs`, whose header explains them): the same fold as the
//! impersonation check, every member of a colliding group tagged, computed from the current
//! members only, placeholder names never colliding, one linear pass.
//!
//! The block marked `//@@` is a VERBATIM copy of the web module's pure part, as
//! `visual_fold.rs` copies its items; `tests::copies_match_the_web_ui` fails when it drifts.
//! To update: re-copy the block. The desktop glue below it decides who is current and what a
//! member's ID text is.

#![allow(dead_code, clippy::all)]

use super::Chat;
use super::model::{Member, Room};
use super::visual_fold::comparison_folds;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

//@@ name_collision.rs
/// Between a name and its tag: `Ravon · 6TYP`.
pub const NAME_TAG_SEPARATOR: &str = " · ";

/// The separator's dot and the characters that look like it. A name holding
/// any of them is always tagged, so a tag typed into a nickname cannot pass for
/// a real one (see the module documentation).
pub const TAG_LOOKALIKE_DOTS: &[char] = &[
    '\u{00B7}', // MIDDLE DOT, the separator's
    '\u{0387}', // GREEK ANO TELEIA
    '\u{16EB}', // RUNIC SINGLE PUNCTUATION
    '\u{2022}', // BULLET
    '\u{2027}', // HYPHENATION POINT
    '\u{2219}', // BULLET OPERATOR
    '\u{22C5}', // DOT OPERATOR
    '\u{2E31}', // WORD SEPARATOR MIDDLE DOT
    '\u{30FB}', // KATAKANA MIDDLE DOT
    '\u{A78F}', // LATIN LETTER SINOLOGICAL DOT
    '\u{FF65}', // HALFWIDTH KATAKANA MIDDLE DOT
];

/// Whether `name` holds a character from [`TAG_LOOKALIKE_DOTS`].
pub fn looks_tagged(name: &str) -> bool {
    name.contains(TAG_LOOKALIKE_DOTS)
}

/// The shortest tag shown. Lengthened for a group whose members share a prefix
/// this long (see [`NameTags::new`]).
pub const MIN_TAG_LEN: usize = 4;

/// Shown under a nickname field when the name typed folds to one another
/// current member of the room already uses. Information, never a block and
/// never an accusation: one person with two identities (two devices, or two
/// joins) legitimately uses one name twice.
pub const NAME_TAKEN_WARNING: &str =
    "Someone in this room already uses this name; others will see a short ID next to it.";

/// Shown once an invitation join goes ahead under a name that folds to one
/// another current member already uses. The invitation's nickname prompt
/// cannot say it, because the room's members are unknown until the room is
/// fetched. Informational, as [`NAME_TAKEN_WARNING`].
pub const NAME_TAKEN_ON_JOIN: &str = "Someone in this room already uses your name; \
     others will see a short ID next to it. You can change your name in your \
     member info.";

/// The tooltip on a tag, saying what it is and why it is there.
pub const NAME_TAG_TOOLTIP: &str = "Start of this member's ID. Shown because \
     another member's name looks the same.";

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

/// Whether `candidate`, typed by the member `me`, folds to a name another current member
/// chose: the nickname fields' notice and the join notice. Counts the same current members the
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
    /// entry. It runs once: the room is then no longer pending, so a later sync cannot show
    /// the notice again, and a dismissed notice stays dismissed.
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
        // A complete list that no longer holds the room (left, removed) takes its notice. Not a
        // pending join: its room may be on its way into the list.
        if self.full_list {
            let rooms = &self.rooms;
            self.join_name_notices
                .retain(|k| rooms.iter().any(|r| &r.key == k));
        }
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
            name_taken("k1t", Some(1), &room),
            "a silent newcomer's name is in use"
        );
        assert!(
            !name_taken("kit", Some(7), &room),
            "a newcomer's own name is not"
        );
    }

    /// Every desktop surface that names a member shows the tag (freenet/river#1213). Behaviour
    /// is tested where a surface has a seam (`chat/tests.rs`, `rooms/room_tests.rs`); this pins
    /// the rest. Each needle is the line that puts the tagged name on screen.
    #[test]
    fn the_tag_is_wired_into_every_name_surface() {
        let squashed = |s: &str| s.split_whitespace().collect::<String>();
        let files: &[(&str, &str, &[&str])] = &[
            (
                "conversation.rs",
                include_str!("conversation.rs"),
                &[
                    "super::view::id_tag(format!(\"author-id-tag-{}\",first.key),",
                    "letauthor=plan.shown_name(room,reply.author);",
                    ".map(|id|plan.shown_name(room,*id))",
                    "room.shown_name(m.author)",
                    "ifletSome(tag)=&c.tag{item.description(tag.clone())",
                    "a.tag.hash(&muth);",
                ],
            ),
            (
                "view.rs",
                include_str!("view.rs"),
                &[
                    "id_tag(format!(\"member-id-tag-{}\",m.id),t,p)",
                    "room.shown_name(m.author)",
                    "m.tag.hash(&muth);",
                ],
            ),
            (
                "member_modal.rs",
                include_str!("member_modal.rs"),
                &[
                    ".key(\"member-info-id-tag\")",
                    "(_,Some(t))=>t.shown_name(),",
                    "label(owner.shown_name(),",
                    "label(i.shown_name(),",
                    "super::name_tags::name_taken(typed,Some(m.full_id),&room)",
                ],
            ),
            (
                "details.rs",
                include_str!("details.rs"),
                &["label(owner.shown_name(),"],
            ),
            (
                "overview.rs",
                include_str!("overview.rs"),
                &["room.shown_name(m.author)"],
            ),
            (
                "dm_view.rs",
                include_str!("dm_view.rs"),
                &["model::Member::shown_name"],
            ),
            (
                "dm_picker.rs",
                include_str!("dm_picker.rs"),
                &["clean_name(&m.shown_name())"],
            ),
            (
                "dm_archive.rs",
                include_str!("dm_archive.rs"),
                &["(0,member.shown_name())", ".map(|m|m.shown_name())"],
            ),
            (
                "switcher.rs",
                include_str!("switcher.rs"),
                &["m.shown_name(),"],
            ),
            (
                "search.rs",
                include_str!("search.rs"),
                &["m.shown_name()", "&m.tag"],
            ),
            (
                "mention.rs",
                include_str!("mention.rs"),
                &["tag:m.tag.clone(),"],
            ),
            (
                "notify.rs",
                include_str!("../notify.rs"),
                &["tidy(&room.shown_name(shown.author),AUTHOR_CHARS)"],
            ),
            (
                "rooms/room.rs",
                include_str!("../rooms/room.rs"),
                &[
                    "m.tag=tags.get(m.full_id).map(str::to_owned);",
                    "self.render_md(w,&tags)",
                    "tags.get(m.message.author.0.0)",
                    "letname_of=|id:RiverMemberId|self.shown_member_name(id,&tags);",
                ],
            ),
        ];
        for (name, src, needles) in files {
            let code = squashed(src);
            for needle in *needles {
                assert!(
                    code.contains(&squashed(needle)),
                    "{name}: the name-tag wiring `{needle}` is missing"
                );
            }
        }
    }
}
