//! The plain text a copy of several messages puts on the clipboard (freenet/river#1242), and
//! the glue that finds which messages a selection spans. The rules (whole messages, groups,
//! the quote above the text) are in the web UI's copy of the module documentation.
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
    /// Messages with the same group are shown under one author header, as this client groups
    /// them (see the module documentation). Only equality is used.
    pub group: usize,
    /// The author as the UI shows the name.
    pub author: String,
    /// The time as the UI shows it in the group header ("09:40", or "~09:40" on the web when
    /// the sender's clock ran ahead).
    pub time: String,
    pub quote: Option<CopyQuote>,
    pub text: String,
}

/// `Author (time):` once per group, then each message's quote (a markdown quote, above the
/// text as the UI draws it) and text, with a blank line between messages. No line ends with a
/// space.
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
            for (i, line) in quote.text.lines().enumerate() {
                let line = match (&quote.author, i) {
                    (Some(author), 0) => format!("> {author}: {line}"),
                    _ => format!("> {line}"),
                };
                out.push_str(line.trim_end());
                out.push('\n');
            }
            if quote.text.lines().next().is_none() {
                let line = match &quote.author {
                    Some(author) => format!("> {author}:"),
                    None => ">".to_owned(),
                };
                out.push_str(&line);
                out.push('\n');
            }
        }
        let body: Vec<&str> = item.text.lines().map(str::trim_end).collect();
        out.push_str(body.join("\n").trim_end_matches('\n'));
    }
    out
}
//@@ end

/// The keys of the messages whose BODY text a selection touches, in the order of the selection's
/// texts. A message's author line, time and reply quote are not selectable text here, and a
/// text counts only under the `copy-body` element of its `msg-<key>` row (`BODY_KEY`), so
/// nothing else of a message can pull it into a copy. A message is copied whole.
pub(super) fn picked_keys(selection: &rune::TextSelection) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for t in selection.texts().iter().filter(|t| t.is_selected()) {
        let mut row: Option<&str> = None;
        for seg in t.path().split('/') {
            if let Some(k) = seg.strip_prefix("msg-") {
                row = Some(k);
            } else if seg == BODY_KEY
                && let Some(k) = row
                && !keys.iter().any(|x| x == k)
            {
                keys.push(k.to_owned());
            }
        }
    }
    keys
}

/// The key of the element holding a message's body text (`msg-<key>/.../copy-body`).
pub(super) const BODY_KEY: &str = "copy-body";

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
    fn no_line_ends_with_a_space() {
        let items = [
            reply(
                item(1, "Maya Chen", "09:46", "one  \ntwo \n\n"),
                Some("Jonas"),
                "",
            ),
            reply(item(2, "Jonas", "09:47", "x"), None, "first \n\nthird"),
        ];
        let text = format_messages_for_copy(&items);
        assert_eq!(
            text,
            "Maya Chen (09:46):\n> Jonas:\none\ntwo\n\nJonas (09:47):\n> first\n>\n> third\nx"
        );
        assert!(text.lines().all(|l| l == l.trim_end()));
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
