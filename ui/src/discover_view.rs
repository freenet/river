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

#[cfg(test)]
mod tests {
    /// Browsing must leave no trace on the hosted page: nothing in the view
    /// logic or the component may write the rooms map, the chat delegate or
    /// browser storage.
    #[test]
    fn discover_never_writes_rooms_the_delegate_or_storage() {
        for (name, src) in [
            ("discover_view.rs", include_str!("discover_view.rs")),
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

    /// Strip `//` comments so doc comments cannot satisfy or trip source checks.
    fn strip_line_comments(src: &str) -> String {
        src.lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Cards must not repeat "Name as Atlas listed it"; Atlas attribution for the
    /// directory lives once in the view subtitle under the "Discover rooms" heading.
    #[test]
    fn discover_cards_omit_repetitive_listed_name_and_view_shows_subtitle() {
        let component = strip_line_comments(
            include_str!("components/discover.rs")
                .split("#[cfg(test)]")
                .next()
                .unwrap(),
        );
        let view = strip_line_comments(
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
        let (pane_body, card_src) = after_pane
            .split_once("fn Card(")
            .expect("DiscoverPane before Card");
        assert_eq!(
            pane_body.matches(r#""{DISCOVER_SUBTITLE}""#).count(),
            1,
            "DiscoverPane must interpolate DISCOVER_SUBTITLE once in the view header"
        );
        assert_eq!(
            pane_body
                .matches(r#""data-testid": "discover-subtitle""#)
                .count(),
            1,
            "DiscoverPane must render a single discover-subtitle element"
        );
        assert!(
            !card_src.contains("DISCOVER_SUBTITLE"),
            "Card must not repeat DISCOVER_SUBTITLE per card"
        );
    }
}
