//! A short member-ID tag next to names that two or more current members share
//! (freenet/river#1213).
//!
//! River nicknames are not unique, and a message is shown under its author's
//! nickname, so two members both called `Ravon` look identical everywhere a
//! name renders. The impersonation check in [`crate::util::confusable`] only
//! fires for a name that folds onto the owner's or a deputy's, on purpose. This
//! module covers the ordinary case: when two or more current members' names
//! fold together, EVERY one of them is shown with a short prefix of their member
//! ID, e.g. `Ravon · 6TYP`. The ID is derived from the member's key, so it
//! cannot be chosen, and it is the same "Member ID" the member-info dialog
//! already shows.
//!
//! ## Rules
//!
//! * **Same fold as the impersonation check.** Two names collide when they agree
//!   under either of [`crate::util::confusable::comparison_folds`]: case,
//!   look-alike letters, stripped accents and removed spaces. A look-alike gets
//!   the tag as surely as an exact copy does.
//! * **Symmetric.** Every member of a colliding group is tagged, so the tag
//!   never suggests that one holder of the name is the real one. Which member
//!   took the name first is not something peers can agree on.
//! * **From the current member set only.** Computed from scratch every time, so
//!   a tag disappears as soon as the collision does (a member leaves, is pruned
//!   or renames). Nothing is stored.
//! * **Unchosen names never collide.** A member with no record yet (`Unknown`),
//!   a nickname this viewer cannot decrypt (`[Encrypted: …]`) or one that
//!   sanitises to nothing (`Unnamed`) shows a placeholder that is a function of
//!   the room's sync state, not something the member chose. During a sync gap a
//!   dozen members show the same placeholder at once; tagging all of them would
//!   light the whole member list up with IDs for a state that fixes itself, and
//!   the tag would then mean nothing when it matters. Callers pass `None` for
//!   such a member. A generated handle (`Amber Worm`) IS a real name that
//!   readers see, so two members holding the same one are tagged.
//! * **Linear.** One pass folds each name once and joins members through two
//!   hash maps (one per fold), so a 2000-member room costs 2000 folds, not
//!   2000² comparisons.
//!
//! The pure parts of this file are copied verbatim into the desktop app
//! (`apps/river-app/src/chat/name_tags.rs`), whose `copies_match_the_web_ui`
//! test fails when a copy drifts.

use crate::util::confusable::comparison_folds;
use river_core::room_state::member::MemberId;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// Between a name and its tag: `Ravon · 6TYP`.
pub const NAME_TAG_SEPARATOR: &str = " · ";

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
pub const NAME_TAKEN_ON_JOIN: &str = "Someone in this room already uses the name \
     you joined with; others will see a short ID next to it. You can change your \
     name in your member info.";

/// The tooltip on a tag, saying what it is and why it is there.
pub const NAME_TAG_TOOLTIP: &str = "Start of this member's ID. Shown because \
     another member's name looks the same.";

/// The short member-ID tag each member whose name collides must show.
#[derive(Clone, Debug, PartialEq)]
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
        let mut ids: Vec<K> = Vec::new();
        let mut parent: Vec<usize> = Vec::new();
        let mut seen: HashSet<K> = HashSet::new();
        // First member seen per fold; a later member with the same fold joins its group.
        let mut first: [HashMap<String, usize>; 2] = [HashMap::new(), HashMap::new()];
        for (id, name) in members {
            let Some(name) = name else { continue };
            if !seen.insert(id) {
                continue;
            }
            let folds = comparison_folds(name);
            if folds[0].is_empty() {
                // Folds to nothing: matches nothing, as in the impersonation check.
                continue;
            }
            let at = ids.len();
            ids.push(id);
            parent.push(at);
            for (by_fold, fold) in first.iter_mut().zip(folds) {
                if fold.is_empty() {
                    continue;
                }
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
        for members in groups.values().filter(|g| g.len() > 1) {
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
    let mine = comparison_folds(candidate);
    if mine[0].is_empty() {
        return false;
    }
    members.into_iter().any(|(id, name)| {
        Some(id) != me
            && name.is_some_and(|name| {
                let theirs = comparison_folds(name);
                !theirs[0].is_empty()
                    && (theirs[0] == mine[0] || (!mine[1].is_empty() && theirs[1] == mine[1]))
            })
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
// Web UI glue (not copied to the desktop app).
// ---------------------------------------------------------------------------

/// The name `id` chose, as this viewer renders it, or `None` when they are
/// shown under a placeholder: no `member_info` record (`Unknown`), a nickname
/// this viewer cannot decrypt (`[Encrypted: …]`), or one that sanitises to
/// nothing (`Unnamed`). Decided from the state, never by matching the
/// placeholder's text, so a member who types `Unknown` still has a name.
pub(crate) fn chosen_name(
    member_info: &river_core::room_state::member_info::MemberInfoV1,
    id: MemberId,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Option<String> {
    let sealed = &member_info.canonical(id)?.member_info.preferred_nickname;
    let raw = crate::util::ecies::unseal_bytes_with_secrets(sealed, secrets).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    if comparison_folds(&raw)[0].is_empty() {
        return None;
    }
    Some(crate::util::display_name::sanitize_display_name(&raw))
}

/// The current members' chosen names, each with [`chosen_name`]: the owner,
/// everyone in the members list, and the room's newcomers (provisional
/// members, who post under a name like anyone else). Members kept only as ban
/// evidence are left out, as the @mention pickers leave them out.
pub(crate) fn current_member_names(
    state: &river_core::room_state::ChatRoomStateV1,
    owner_vk: &ed25519_dalek::VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
) -> Vec<(MemberId, Option<String>)> {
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
        .map(|id| (id, chosen_name(&state.member_info, id, secrets)))
        .collect()
}

/// [`NameTags`] for a room's current members. Build it once per render of a
/// surface, outside any per-member or per-message loop.
pub(crate) fn name_tags_for_room(
    state: &river_core::room_state::ChatRoomStateV1,
    owner_vk: &ed25519_dalek::VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
) -> NameTags<MemberId> {
    let names = current_member_names(state, owner_vk, secrets);
    NameTags::new(
        names.iter().map(|(id, name)| (*id, name.as_deref())),
        |id: MemberId| member_id_text(id.0 .0),
    )
}

/// Whether `candidate`, typed by `me` (`None` before joining), folds to a name
/// another current member of the room uses: the nickname-field warning.
pub(crate) fn name_taken_in_room(
    candidate: &str,
    me: Option<MemberId>,
    state: &river_core::room_state::ChatRoomStateV1,
    owner_vk: &ed25519_dalek::VerifyingKey,
    secrets: &HashMap<u32, [u8; 32]>,
) -> bool {
    let names = current_member_names(state, owner_vk, secrets);
    name_taken_by_another(
        candidate,
        me,
        names.iter().map(|(id, name)| (*id, name.as_deref())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(names: &[(u32, Option<&str>)]) -> NameTags<u32> {
        NameTags::new(names.iter().copied(), |id: u32| {
            member_id_text(i64::from(id) * 0x0101_0101_0101)
        })
    }

    #[test]
    fn unique_names_get_no_tag() {
        let t = tags(&[(1, Some("Ravon")), (2, Some("Alice")), (3, Some("Bob"))]);
        assert!(t.is_empty());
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

    /// 2000 members, the size the issue names, all sharing one name in the worst
    /// case and all distinct in the common one, then 50,000 to show the cost is
    /// linear: a pairwise comparison would make that run take minutes.
    #[test]
    fn large_rooms_are_linear() {
        let names: Vec<String> = (0..2000).map(|i| format!("Member {i}")).collect();
        let start = std::time::Instant::now();
        let t = NameTags::new(
            names
                .iter()
                .enumerate()
                .map(|(i, n)| (i as u32, Some(n.as_str()))),
            |id: u32| member_id_text(i64::from(id)),
        );
        assert!(t.is_empty());
        let same = NameTags::new((0..2000u32).map(|i| (i, Some("Ravon"))), |id: u32| {
            member_id_text(i64::from(id) << 24)
        });
        assert_eq!(same.len(), 2000);
        let distinct: HashSet<&str> = (0..2000u32).filter_map(|i| same.get(i)).collect();
        assert_eq!(distinct.len(), 2000, "every tag in one group is distinct");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "2000-member rooms took {:?}",
            start.elapsed()
        );
        let big: Vec<String> = (0..50_000).map(|i| format!("Member {i}")).collect();
        let start = std::time::Instant::now();
        let t = NameTags::new(
            big.iter()
                .enumerate()
                .map(|(i, n)| (i as u32, Some(n.as_str()))),
            |id: u32| member_id_text(i64::from(id)),
        );
        assert!(t.is_empty());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "50,000 members took {:?}",
            start.elapsed()
        );
    }

    /// A source file with whitespace removed, so formatting cannot break a
    /// needle. The needles are render lines, which no test in those files
    /// spells out.
    fn squashed(src: &str) -> String {
        src.split_whitespace().collect()
    }

    /// Every web surface that names a member is wired to the tag, and both
    /// prompts that pick a name are wired to the name-in-use notice (freenet/river#1213).
    /// Behaviour is tested where a surface has a pure seam
    /// (`colliding_author_names_carry_member_id_tags`,
    /// `newcomers_with_colliding_names_carry_member_id_tags`, the tests above);
    /// this pins the render sites that have none. Each needle is the line that
    /// puts the tag or the notice on screen, so deleting it fails here.
    #[test]
    fn the_tag_is_wired_into_every_name_surface() {
        let files: &[(&str, &str, &[&str])] = &[
            (
                "conversation.rs",
                include_str!("../components/conversation.rs"),
                &[
                    // author line
                    "member_id_tag(\"message-author-id-tag\",tag)",
                    // mention chips and reply quotes are rendered from the tagged names
                    "tagged_names=member_names.iter().map(|(id,name)|(*id,tagged(name,name_tags.get(*id))))",
                    "tag_reply_author(&mutreply_strip,messages_state,name_tags);",
                    // join/leave event summaries
                    "names:vec![tagged(&author_name,name_tags.get(author_id))]",
                    ".push(tagged(&author_name,name_tags.get(author_id)));",
                    // reactor list
                    "tagged(&name,name_tags.get(*reactor_id))",
                    // the reply banner gets the group's tag
                    "author_tag:group.author_tag.clone(),",
                    "author_tag:reply_author_tag.clone(),",
                    // mention autocomplete, composer and edit form
                    "name_tags:composer_name_tags,",
                    "name_tags:name_tags.clone(),",
                ],
            ),
            (
                "conversation/message_input.rs",
                include_str!("../components/conversation/message_input.rs"),
                &["ctx.author_tag.as_deref()", "name_tags:name_tags.clone()"],
            ),
            (
                "conversation/mention.rs",
                include_str!("../components/conversation/mention.rs"),
                &["\"data-testid\":\"mention-option-id-tag\""],
            ),
            (
                "members.rs",
                include_str!("../components/members.rs"),
                &[
                    "member_id_tag(\"member-list-id-tag\"",
                    "member_id_tag(\"newcomer-id-tag\"",
                    "Appointer::Member(name,id)=>{crate::util::name_collision::tagged(name,name_tags.get(*id))}",
                ],
            ),
            (
                "members/member_info_modal.rs",
                include_str!("../components/members/member_info_modal.rs"),
                &["badge.appointer_names(&name_tags)"],
            ),
            (
                "members/member_info_modal/nickname_field.rs",
                include_str!("../components/members/member_info_modal/nickname_field.rs"),
                &[
                    "\"data-testid\":\"nickname-taken-notice\"",
                    "\"data-testid\":\"member-info-id-tag\"",
                    "name_taken_in_room(",
                ],
            ),
            (
                "direct_messages/dm_thread_modal.rs",
                include_str!("../components/direct_messages/dm_thread_modal.rs"),
                &[
                    "member_id_tag(\"dm-thread-peer-id-tag\"",
                    "member_id_tag(\"dm-author-id-tag\"",
                ],
            ),
            (
                "direct_messages/invite_via_dm_picker_modal.rs",
                include_str!("../components/direct_messages/invite_via_dm_picker_modal.rs"),
                &["tags.get(target_peer)"],
            ),
            (
                "room_list/dm_rail_section.rs",
                include_str!("../components/room_list/dm_rail_section.rs"),
                &[
                    "member_id_tag(\"dm-rail-peer-id-tag\"",
                    "member_id_tag(\"dm-archived-peer-id-tag\"",
                    "peer_tag:name_tags.get(peer).map(str::to_owned),",
                    "letpeer_tag=meta.and_then(|m|m.tags.get(*peer))",
                ],
            ),
            (
                "app/notifications.rs",
                include_str!("../components/app/notifications.rs"),
                &["letsender_name=crate::util::name_collision::tagged(&sender_name,sender_tag.as_deref());"],
            ),
            (
                "viewed_room.rs",
                include_str!("../components/viewed_room.rs"),
                &[
                    "member_id_tag(\"viewed-room-author-id-tag\"",
                    "member_id_tag(\"viewed-room-member-id-tag\"",
                    "\"data-testid\":\"viewed-room-nickname-taken-notice\"",
                    "taken:names_in_use(&owner_vk)",
                ],
            ),
            (
                "get_response.rs",
                include_str!("../components/app/freenet_api/response_handler/get_response.rs"),
                &["crate::util::name_collision::NAME_TAKEN_ON_JOIN"],
            ),
        ];
        for (name, src, needles) in files {
            let code = squashed(src);
            for needle in *needles {
                let needle: String = needle.split_whitespace().collect();
                assert!(
                    code.contains(&needle),
                    "{name}: the name-collision wiring `{needle}` is missing"
                );
            }
        }
    }
}
