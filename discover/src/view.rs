//! The rules behind a Discover Rooms view (freenet/river#975, R2 of #972):
//! what each state of [`DiscoverIndex`] shows, how search and tag chips narrow
//! the list, and how Atlas's text is attributed. The web UI renders them in
//! `ui/src/components/discover.rs`, the native app in
//! `apps/river-app/src/chat/discover.rs`.

pub use crate::activity::activity_label;
use crate::activity::most_active_first;
use crate::atlas::{Availability, RoomHit, TextSource};
use crate::{DiscoverIndex, Unavailable};

/// What the view shows for one state of the index.
#[derive(Debug, Clone, PartialEq)]
pub enum Pane<'a> {
    Loading,
    /// A real failure: distinct from `Empty`, and offers Retry.
    Error(&'static str),
    /// A verified index with no listed rooms.
    Empty,
    /// Rooms are listed but safe search lets none through.
    Hidden,
    List(&'a [RoomHit]),
}

pub const ERROR_MESSAGE: &str = "Discover is unavailable right now. Try again.";
/// What each pane says, the same in every client.
pub const LOADING_TITLE: &str = "Looking for public rooms";
pub const LOADING_BODY: &str = "Asking the network. This can take a few seconds.";
pub const EMPTY_TITLE: &str = "Public rooms will appear here soon.";
pub const HIDDEN_TITLE: &str = "All listed rooms are hidden by safe search.";
/// Under the empty and hidden panes: a room link is the other way in.
pub const LINK_HINT: &str = "Have a link to a room? Open it to read and join.";
pub const NO_MATCH: &str = "No rooms match your search.";
/// Quiet subtitle shown once under the "Discover rooms" heading so Atlas
/// attribution for the directory does not repeat on every card.
pub const DISCOVER_SUBTITLE: &str = "Public rooms indexed by Atlas";

pub fn pane(index: &DiscoverIndex) -> Pane<'_> {
    match index {
        DiscoverIndex::Loading => Pane::Loading,
        DiscoverIndex::Unavailable(reason) => Pane::Error(match reason {
            // Every reason reads the same to a user; the reasons stay distinct
            // in the index so tests and logs can tell them apart.
            Unavailable::PointerNeverPublished
            | Unavailable::PointerWithdrawn
            | Unavailable::PointerRolledBack
            | Unavailable::PointerCompeting
            | Unavailable::PointerUnreachable
            | Unavailable::PointerInvalid(_)
            | Unavailable::IndexNotFound
            | Unavailable::IndexInvalid(_)
            | Unavailable::BadAnchor => ERROR_MESSAGE,
        }),
        DiscoverIndex::Empty => Pane::Empty,
        DiscoverIndex::Hidden => Pane::Hidden,
        DiscoverIndex::Ready(hits) => Pane::List(hits),
    }
}

/// Who said a card's text. Never styled or worded as the owner's own.
pub fn attribution(source: Option<TextSource>) -> &'static str {
    match source {
        Some(TextSource::Curator) => "Curated by Atlas",
        Some(TextSource::Llm) => "Summarised by Atlas (automated)",
        None => "From Atlas",
    }
}

/// Anything but `Live` is a quiet note, never a hidden or "dead" room (Atlas's
/// `Unreachable` is not a takedown).
pub fn availability_note(a: Availability) -> Option<&'static str> {
    match a {
        Availability::Live => None,
        Availability::Unreachable | Availability::Stale | Availability::Unknown => {
            Some("may be unavailable")
        }
    }
}

/// The tags to offer as chips: each tag once (compared without case), most
/// listed first, then alphabetical.
pub fn tag_chips(hits: &[RoomHit]) -> Vec<String> {
    counted_tags(hits).into_iter().map(|(t, _)| t).collect()
}

/// The most chips in the short row, before those switched on.
pub const SHORT_CHIPS: usize = 3;

/// The one short row shown until all the tags are asked for: the
/// [`SHORT_CHIPS`] most listed, leaving out a tag on more than half the rooms,
/// which narrows little (unless there is no other), and then every tag in `selected`, so a filter in force
/// can be switched off. All of them when there are no more than that.
pub fn short_chips(hits: &[RoomHit], selected: &[String]) -> Vec<String> {
    let all = counted_tags(hits);
    if all.len() <= SHORT_CHIPS {
        return all.into_iter().map(|(t, _)| t).collect();
    }
    let on = |t: &str| {
        selected
            .iter()
            .any(|s| s.to_lowercase() == t.to_lowercase())
    };
    let rare = all.iter().any(|(_, n)| n * 2 <= hits.len());
    let (mut short, mut rest) = (Vec::new(), Vec::new());
    for (tag, count) in all {
        if short.len() < SHORT_CHIPS && (!rare || count * 2 <= hits.len()) {
            short.push(tag);
        } else if on(&tag) {
            rest.push(tag);
        }
    }
    short.append(&mut rest);
    short
}

/// Each tag once, as first spelled, with how many rooms list it.
fn counted_tags(hits: &[RoomHit]) -> Vec<(String, usize)> {
    // Indexed by the folded tag, so a large index costs one pass, not one pass
    // per distinct tag; the first spelling seen is the one shown.
    let mut counts: Vec<(String, String, usize)> = Vec::new();
    let mut at: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let tags = hits
        .iter()
        .enumerate()
        .flat_map(|(i, h)| h.tags.iter().map(move |t| (i, t)));
    let mut in_hit = std::collections::HashSet::new();
    for (hit, tag) in tags {
        let lower = tag.to_lowercase();
        // Once per room, however many spellings of it the room lists.
        if lower.is_empty() || !in_hit.insert((hit, lower.clone())) {
            continue;
        }
        match at.get(&lower) {
            Some(&i) => counts[i].2 += 1,
            None => {
                at.insert(lower.clone(), counts.len());
                counts.push((lower, tag.clone(), 1));
            }
        }
    }
    counts.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    counts.into_iter().map(|(_, shown, n)| (shown, n)).collect()
}

fn score(h: &RoomHit, q: &str) -> u8 {
    if h.title.to_lowercase().contains(q) {
        3
    } else if h.tags.iter().any(|t| t.to_lowercase().contains(q)) {
        2
    } else if h.snippet.to_lowercase().contains(q) {
        1
    } else {
        0
    }
}

/// `hits` narrowed to those matching `text` (over title, snippet and tags) and
/// carrying every selected tag. With text, better matches (title, then tag, then
/// snippet) come first; then featured rooms, then the most active at `now` (Unix
/// seconds), with those Atlas could not reach last, and otherwise the input order
/// is kept.
pub fn narrow(hits: &[RoomHit], text: &str, tags: &[String], now: u64) -> Vec<RoomHit> {
    narrowed(hits, text, tags, now)
        .into_iter()
        .cloned()
        .collect()
}

/// [`narrow`], borrowing the hits rather than copying them.
pub fn narrowed<'a>(
    hits: &'a [RoomHit],
    text: &str,
    tags: &[String],
    now: u64,
) -> Vec<&'a RoomHit> {
    let q = text.trim().to_lowercase();
    let wanted: Vec<String> = tags.iter().map(|t| t.to_lowercase()).collect();
    let mut scored: Vec<(u8, &RoomHit)> = hits
        .iter()
        .filter(|h| {
            wanted
                .iter()
                .all(|w| h.tags.iter().any(|t| t.to_lowercase() == *w))
        })
        .filter_map(|h| {
            if q.is_empty() {
                Some((0, h))
            } else {
                let s = score(h, &q);
                (s > 0).then_some((s, h))
            }
        })
        .collect();
    let unreachable = |h: &RoomHit| h.availability == Availability::Unreachable;
    // Stable: what is equal keeps Atlas's order.
    scored.sort_by(|(sa, a), (sb, b)| {
        sb.cmp(sa)
            .then(b.featured.cmp(&a.featured))
            .then(unreachable(a).cmp(&unreachable(b)))
            .then_with(|| most_active_first(a.activity.as_ref(), b.activity.as_ref(), now))
    });
    scored.into_iter().map(|(_, h)| h).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn hit(title: &str, snippet: &str, tags: &[&str], featured: bool) -> RoomHit {
        RoomHit {
            owner_key: title.to_string(),
            subject_id: title.to_string(),
            title: title.to_string(),
            snippet: snippet.to_string(),
            snippet_source: Some(TextSource::Curator),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            featured,
            added_at: 0,
            availability: Availability::Live,
            last_verified_at: None,
            landing: Some("general".into()),
            has_adult_sections: Some(false),
            config_version: None,
            activity: None,
        }
    }

    #[test]
    fn every_failure_is_an_error_and_never_empty() {
        for reason in [
            Unavailable::PointerNeverPublished,
            Unavailable::PointerWithdrawn,
            Unavailable::PointerRolledBack,
            Unavailable::PointerCompeting,
            Unavailable::PointerUnreachable,
            Unavailable::PointerInvalid("x".into()),
            Unavailable::IndexNotFound,
            Unavailable::IndexInvalid("x".into()),
            Unavailable::BadAnchor,
        ] {
            let failed = DiscoverIndex::Unavailable(reason);
            let p = pane(&failed);
            assert_eq!(p, Pane::Error(ERROR_MESSAGE));
            assert_ne!(p, pane(&DiscoverIndex::Empty));
        }
    }

    #[test]
    fn the_other_states_map_one_to_one() {
        assert_eq!(pane(&DiscoverIndex::Loading), Pane::Loading);
        assert_eq!(pane(&DiscoverIndex::Empty), Pane::Empty);
        assert_eq!(pane(&DiscoverIndex::Hidden), Pane::Hidden);
        let hits = vec![hit("a", "", &[], false)];
        assert_eq!(pane(&DiscoverIndex::Ready(hits.clone())), Pane::List(&hits));
    }

    #[test]
    fn attribution_never_reads_as_the_owner() {
        assert_eq!(attribution(Some(TextSource::Curator)), "Curated by Atlas");
        assert_eq!(
            attribution(Some(TextSource::Llm)),
            "Summarised by Atlas (automated)"
        );
        assert_eq!(attribution(None), "From Atlas");
    }

    #[test]
    fn only_a_live_room_goes_without_the_note() {
        assert_eq!(availability_note(Availability::Live), None);
        for a in [
            Availability::Unreachable,
            Availability::Stale,
            Availability::Unknown,
        ] {
            let note = availability_note(a).unwrap();
            assert_eq!(note, "may be unavailable");
            assert!(!note.to_lowercase().contains("dead"));
        }
    }

    #[test]
    fn narrowing_matches_title_snippet_and_tags_without_case() {
        let hits = vec![
            hit("Rust Lounge", "chat about code", &["dev"], false),
            hit("Gardeners", "plants and RUST on tools", &["hobby"], false),
            hit("Cooking", "recipes", &["Rusty"], false),
            hit("Music", "songs", &["art"], false),
        ];
        let got: Vec<_> = narrow(&hits, "rust", &[], NOW)
            .into_iter()
            .map(|h| h.title)
            .collect();
        // Title match first, then tag, then snippet.
        assert_eq!(got, ["Rust Lounge", "Cooking", "Gardeners"]);
        assert!(narrow(&hits, "zzz", &[], NOW).is_empty());
        assert_eq!(narrow(&hits, "  ", &[], NOW).len(), 4);
    }

    #[test]
    fn selected_tags_must_all_be_present_and_order_is_kept() {
        let hits = vec![
            hit("A", "", &["x", "y"], true),
            hit("B", "", &["x"], false),
            hit("C", "", &["X", "y"], false),
        ];
        let got = |tags: &[&str]| -> Vec<String> {
            narrow(
                &hits,
                "",
                &tags.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
                NOW,
            )
            .into_iter()
            .map(|h| h.title)
            .collect()
        };
        assert_eq!(got(&["x"]), ["A", "B", "C"]);
        assert_eq!(got(&["x", "y"]), ["A", "C"]);
        assert!(got(&["nope"]).is_empty());
    }

    #[test]
    fn active_rooms_come_first_after_better_matches_and_featured_rooms() {
        use crate::activity::Activity;
        let room = |title: &str, tags: &[&str], featured, ago: Option<u64>| RoomHit {
            activity: ago.and_then(|a| Activity::decode(&format!("{NOW}.{}.5", NOW - a))),
            ..hit(title, "", tags, featured)
        };
        let day = 24 * 3600;
        let mut gone = room("Gone chat", &[], false, None);
        gone.availability = Availability::Unreachable;
        let by_tag = room("Featured", &["chat"], true, None);
        let hits = vec![
            gone,
            by_tag,
            room("Quiet chat", &[], false, Some(20 * day)),
            room("Unmeasured chat", &[], false, None),
            room("Busy", &["chat"], false, Some(60)),
            room("Lively chat", &[], false, Some(60)),
            room("Featured chat", &[], true, None),
        ];
        let got = |text| -> Vec<String> {
            narrow(&hits, text, &[], NOW)
                .into_iter()
                .map(|h| h.title)
                .collect()
        };
        assert_eq!(
            got(""),
            [
                "Featured",
                "Featured chat",
                "Busy",
                "Lively chat",
                "Unmeasured chat",
                "Quiet chat",
                "Gone chat"
            ]
        );
        // "Featured" and "Busy" match by their tags only.
        assert_eq!(
            got("chat"),
            [
                "Featured chat",
                "Lively chat",
                "Unmeasured chat",
                "Quiet chat",
                "Gone chat",
                "Featured",
                "Busy"
            ]
        );
    }

    #[test]
    fn chips_list_each_tag_once_most_common_first() {
        let hits = vec![
            hit("A", "", &["Chat", "dev"], false),
            hit("B", "", &["chat", "art"], false),
            hit("C", "", &["dev", "chat", ""], false),
        ];
        assert_eq!(tag_chips(&hits), ["Chat", "dev", "art"]);
    }

    #[test]
    fn the_short_row_leaves_out_tags_most_rooms_have_but_not_ones_switched_on() {
        let hits = vec![
            hit("A", "", &["chat", "freenet", "music"], false),
            hit("B", "", &["chat", "freenet", "art"], false),
            hit("C", "", &["chat", "games"], false),
            hit("D", "", &["Chat", "zoo"], false),
        ];
        let on = |tags: &[&str]| tags.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert_eq!(short_chips(&hits, &[]), ["freenet", "art", "games"]);
        assert_eq!(
            short_chips(&hits, &on(&["ZOO", "chat", "art"])),
            ["freenet", "art", "games", "chat", "zoo"]
        );
        // Few enough to show whole, common ones too.
        assert_eq!(short_chips(&hits[2..], &[]), ["chat", "games", "zoo"]);
        assert!(short_chips(&[], &[]).is_empty());
        // Every tag on every room: still a row, not only "More tags".
        let mut one = hits[..1].to_vec();
        one[0].tags = ["d", "c", "b", "a"].map(String::from).to_vec();
        assert_eq!(short_chips(&one, &[]), ["a", "b", "c"]);
        // Two spellings on one room are one room with the tag, not two.
        let mut two = vec![one[0].clone(), one[0].clone(), one[0].clone()];
        two[0].tags = ["Art", "art", "b", "c", "d"].map(String::from).to_vec();
        two[1].tags = vec!["b".into()];
        two[2].tags = vec![];
        assert_eq!(short_chips(&two, &[]), ["Art", "c", "d"]);
    }
}
