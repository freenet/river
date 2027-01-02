//! The web UI's Discover Rooms view state (freenet/river#975, R2 of #972).
//! The rules for what each state of the index shows, and how search and tag
//! chips narrow the list, are shared with the native app in
//! [`river_discover::view`]; the rendering is `components::discover`. Nothing
//! here touches signals other than [`DISCOVER_OPEN`], and nothing here writes
//! `ROOMS`, the chat delegate or browser storage (browsing on try.freenet.org
//! must leave no trace).

use dioxus::prelude::*;
pub use river_discover::view::*;

/// Whether the Discover view fills the main pane. Session-only.
pub static DISCOVER_OPEN: GlobalSignal<bool> = Global::new(|| false);

/// Whether two spellings are one tag, as the filter ([`narrow`]) takes them.
pub fn same_tag(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `chips` and any selected tag missing from them: a tag kept from an earlier
/// visit still narrows the list when the index no longer has it, so it needs a
/// chip to switch it off.
pub fn with_selected(mut chips: Vec<String>, selected: &[String]) -> Vec<String> {
    for tag in selected {
        if !chips.iter().any(|c| same_tag(c, tag)) {
            chips.push(tag.clone());
        }
    }
    chips
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_selected_tag_always_has_one_chip() {
        let chips = || vec!["chat".to_string(), "\u{d6}dland".to_string()];
        let with = |tag: &str| super::with_selected(chips(), &[tag.to_string()]);
        assert_eq!(with("gone"), ["chat", "\u{d6}dland", "gone"]);
        // Listed under another case now, beyond ASCII too.
        assert_eq!(with("\u{f6}dland"), chips());
        assert!(super::same_tag("\u{f6}dland", "\u{d6}dland"));
    }

    /// Browsing must leave no trace on the hosted page: nothing in the view
    /// logic or the component may write the rooms map, the chat delegate or
    /// browser storage.
    #[test]
    fn discover_never_writes_rooms_the_delegate_or_storage() {
        for (name, src) in [
            ("discover_view.rs", include_str!("discover_view.rs")),
            ("discover_return.rs", include_str!("discover_return.rs")),
            (
                "components/discover.rs",
                include_str!("components/discover.rs"),
            ),
            (
                "river-discover view.rs",
                include_str!("../../discover/src/view.rs"),
            ),
        ] {
            // Only the code before the test module counts.
            let code = src.split("#[cfg(test)]").next().unwrap();
            for banned in [
                "ROOMS.write",
                "ROOMS.with_mut",
                "chat_delegate",
                "save_rooms",
                "localStorage",
                "local_storage",
                "sessionStorage",
                "set_item",
            ] {
                assert!(!code.contains(banned), "{name} must not use {banned}");
            }
        }
    }

    /// Cards must not repeat "Name as Atlas listed it"; Atlas attribution for the
    /// directory lives once in the view subtitle under the "Discover rooms" heading.
    #[test]
    fn discover_cards_omit_repetitive_listed_name_and_view_shows_subtitle() {
        let component = crate::util::strip_comments(
            include_str!("components/discover.rs")
                .split("#[cfg(test)]")
                .next()
                .unwrap(),
        );
        let view = crate::util::strip_comments(
            include_str!("../../discover/src/view.rs")
                .split("#[cfg(test)]")
                .next()
                .unwrap(),
        );
        assert!(
            !view.contains("LISTED_NAME") && !view.contains("Name as Atlas listed it"),
            "river-discover view.rs must not define LISTED_NAME"
        );
        assert!(
            !component.contains("LISTED_NAME") && !component.contains("Name as Atlas listed it"),
            "components/discover.rs must not render the per-card listed-name label"
        );
        let after_pane = component
            .split_once("pub fn DiscoverPane(")
            .expect("DiscoverPane exists")
            .1;
        let (pane_header, pane_rest) = after_pane
            .split_once("match pane(&index)")
            .expect("DiscoverPane header precedes pane match");
        assert_eq!(
            pane_header.matches(r#""{DISCOVER_SUBTITLE}""#).count(),
            1,
            "DiscoverPane must interpolate DISCOVER_SUBTITLE once in the view header"
        );
        assert_eq!(
            pane_header
                .matches(r#""data-testid": "discover-subtitle""#)
                .count(),
            1,
            "DiscoverPane must render a single discover-subtitle element in the view header"
        );
        assert!(
            !pane_rest.contains("DISCOVER_SUBTITLE"),
            "DISCOVER_SUBTITLE must appear only in the view header, not in pane bodies or cards"
        );
    }
}
