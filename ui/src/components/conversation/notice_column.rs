//! The column for what stands in the composer's place.

use dioxus::prelude::*;

/// Lines a notice up with the message box it replaces: the composer's centred
/// column and side padding on a wide window, 16px from each edge on a phone.
/// A notice brings its own box, without side margins.
#[component]
pub fn NoticeColumn(
    /// The space below the notice.
    #[props(default = "pb-4")]
    below: &'static str,
    children: Element,
) -> Element {
    rsx! {
        // Full width, because the panel is a flex column: there the column's auto
        // margins would shrink it to its content.
        div { class: "w-full px-4 md:px-5 {below} conversation-column",
            // Its own wrapper: `.conversation-column > *` resets a direct
            // child's text size, which would beat a notice's `text-sm`.
            div { {children} }
        }
    }
}
