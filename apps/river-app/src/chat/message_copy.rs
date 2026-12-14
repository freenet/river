//! The plain text a copy of several messages puts on the clipboard (freenet/river#1242), and
//! the glue that finds which messages a selection spans.
//!
//! The block marked `//@@` is a VERBATIM copy of the web UI's (`ui/src/util/message_copy.rs`,
//! whose header shows the format); `tests::copies_match_the_web_ui` fails when it drifts.
//! To update: re-copy the block (and its tests).

//@@ message_copy.rs
/// What a reply quotes: the author the UI shows (none for a message that is gone) and the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyQuote {
    pub author: Option<String>,
    pub text: String,
}

/// One message as a copy needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyItem {
    /// Messages with the same group are shown under one author header, as the UI groups
    /// them (same author, same day, within five minutes). Only equality is used.
    pub group: usize,
    /// The author as the UI shows the name.
    pub author: String,
    /// The time as the UI shows it in the group header ("09:40").
    pub time: String,
    pub quote: Option<CopyQuote>,
    pub text: String,
}

/// `Author (time):` once per group, then each message's quote (as a markdown quote, above the text as the UI draws it) and text, with a blank line between messages.
pub fn format_messages_for_copy(items: &[CopyItem]) -> String {
    let mut out = String::new();
    let mut previous: Option<usize> = None;
    for item in items {
        if previous.is_some() {
            out.push_str("\n\n");
        }
        if previous != Some(item.group) {
            out.push_str(&format!("{} ({}):\n", item.author, item.time));
        }
        previous = Some(item.group);
        if let Some(quote) = &item.quote {
            let mut lines = quote.text.lines();
            let first = lines.next().unwrap_or("").trim_end();
            match &quote.author {
                Some(author) => out.push_str(&format!("> {author}: {first}\n")),
                None => out.push_str(&format!("> {first}\n")),
            }
            for line in lines {
                out.push_str(&format!("> {}\n", line.trim_end()));
            }
        }
        out.push_str(item.text.trim_end_matches(['\n', '\r']));
    }
    out
}
//@@ end

use std::collections::HashMap;

/// The copy of a selection that spans more than one message: those messages whole, built from
/// their data. `None` leaves the selection to Rune's own copy, which is right for text inside
/// one message (and for a selection with no message in it).
///
/// `index` maps a message key to its place in `items`. A text belongs to the message whose
/// `msg-<key>` is on its path (`message_el` keys each message that way).
pub(super) fn copy_selection(
    items: &[CopyItem],
    index: &HashMap<String, usize>,
    selection: &rune::TextSelection,
) -> Option<String> {
    let mut picked: Vec<usize> = Vec::new();
    for t in selection.texts().iter().filter(|t| t.is_selected()) {
        let at = t
            .path()
            .split('/')
            .find_map(|seg| seg.strip_prefix("msg-").and_then(|k| index.get(k)))
            .copied();
        if let Some(at) = at
            && !picked.contains(&at)
        {
            picked.push(at);
        }
    }
    if picked.len() < 2 {
        return None;
    }
    picked.sort_unstable();
    let chosen: Vec<CopyItem> = picked.into_iter().map(|i| items[i].clone()).collect();
    Some(format_messages_for_copy(&chosen))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(group: usize, author: &str, time: &str, text: &str) -> CopyItem {
        CopyItem {
            group,
            author: author.into(),
            time: time.into(),
            quote: None,
            text: text.into(),
        }
    }

    fn reply(mut i: CopyItem, author: Option<&str>, text: &str) -> CopyItem {
        i.quote = Some(CopyQuote {
            author: author.map(Into::into),
            text: text.into(),
        });
        i
    }

    #[test]
    fn three_messages_with_a_reply() {
        let items = [
            item(1, "Elena Petrova", "09:40", "Can they accept it later?"),
            reply(
                item(2, "Maya Chen", "09:46", "Yes, whenever they like."),
                Some("Elena Petrova"),
                "Can they accept it later?",
            ),
            item(3, "Elena Petrova", "09:47", "Perfect, thank you!"),
        ];
        assert_eq!(
            format_messages_for_copy(&items),
            "Elena Petrova (09:40):\nCan they accept it later?\n\n\
             Maya Chen (09:46):\n> Elena Petrova: Can they accept it later?\nYes, whenever they like.\n\n\
             Elena Petrova (09:47):\nPerfect, thank you!"
        );
    }

    #[test]
    fn consecutive_messages_of_one_group_share_a_header() {
        let items = [
            item(1, "Maya Chen", "09:14", "Morning all!"),
            item(1, "Maya Chen", "09:15", "Release notes are out."),
            item(2, "Jonas", "09:20", "Thanks"),
        ];
        assert_eq!(
            format_messages_for_copy(&items),
            "Maya Chen (09:14):\nMorning all!\n\nRelease notes are out.\n\nJonas (09:20):\nThanks"
        );
    }

    #[test]
    fn a_multi_line_body_and_a_multi_line_quote_keep_their_lines() {
        let items = [reply(
            item(1, "Maya Chen", "09:46", "one\n\ntwo\n"),
            Some("Jonas"),
            "first\nsecond",
        )];
        assert_eq!(
            format_messages_for_copy(&items),
            "Maya Chen (09:46):\n> Jonas: first\n> second\none\n\ntwo"
        );
    }

    #[test]
    fn a_quote_of_a_message_that_is_gone_has_no_author() {
        let items = [reply(
            item(1, "Maya Chen", "09:46", "Hello"),
            None,
            "Original message unavailable",
        )];
        assert_eq!(
            format_messages_for_copy(&items),
            "Maya Chen (09:46):\n> Original message unavailable\nHello"
        );
    }

    #[test]
    fn a_quote_loses_the_space_a_cut_preview_ends_with() {
        let items = [reply(
            item(1, "Maya Chen", "09:46", "Hi"),
            Some("Jonas"),
            "cut off ",
        )];
        assert_eq!(
            format_messages_for_copy(&items),
            "Maya Chen (09:46):\n> Jonas: cut off\nHi"
        );
    }

    #[test]
    fn nothing_selected_copies_nothing() {
        assert_eq!(format_messages_for_copy(&[]), "");
    }
}

#[cfg(test)]
mod drift {
    /// The block and the tests are verbatim copies of the web UI's; this fails when the web
    /// copy changes or moves, so the two cannot drift apart silently.
    #[test]
    fn copies_match_the_web_ui() {
        let unix = |s: &str| s.replace("\r\n", "\n");
        let web = unix(include_str!("../../../../ui/src/util/message_copy.rs"));
        let mine = unix(include_str!("message_copy.rs"));
        let block = |s: &str| {
            let a = s.find("//@@ message_copy.rs\n").expect("the block's start");
            let b = s.find("\n//@@ end\n").expect("the block's end");
            s[a..b].to_owned()
        };
        assert_eq!(
            block(&web),
            block(&mine),
            "re-copy the block from the web UI"
        );
        let tests = |s: &str| {
            let a = s.find("#[cfg(test)]\nmod tests {").expect("the tests");
            let b = s.find("\n#[cfg(test)]\nmod drift").unwrap_or(s.len());
            s[a..b].trim_end().to_owned()
        };
        assert_eq!(
            tests(&web),
            tests(&mine),
            "re-copy the tests from the web UI"
        );
    }
}
